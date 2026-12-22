// Compressed-time → original-audio-time mapping for offline retranscription.
//
// The batch (cloud) path merges consecutive VAD speech segments into one chunk
// so the model gets context. While merging it *inserts* a short synthetic
// silence (VAD_GAP_SAMPLES = 50 ms) and *drops* the real pause between the
// segments. The provider reports utterance offsets in the compressed uploaded
// chunk (16 kHz WAV as encoded by RemoteAsrProvider), so adding the chunk's
// original start to those offsets puts every sentence after a long pause too
// early. This module keeps an explicit piecewise mapping and converts the
// compressed offsets back to the original recording timeline.
//
// The mapping also covers chunks produced by splitting one over-long VAD
// segment at silence boundaries, overlapping speakers and malformed upstream
// offsets. All outputs are clamped to the original audio duration and a
// sentence never ends before it starts.

use crate::audio::common::TranscriptEntry;
use crate::audio::transcription::provider::TranscriptUtterance;

/// The uploaded WAV header is always written as 16 kHz mono (see
/// `remote_asr_provider::encode_wav_16k`), so provider offsets are measured in
/// units of 1/16 sample regardless of the decoded source sample rate.
pub(crate) const ENCODED_SAMPLE_RATE: f64 = 16_000.0;

/// One contiguous piece of original speech inside the compressed chunk.
///
/// `encoded_*` are offsets in the uploaded (compressed) chunk, in milliseconds
/// at the provider's 16 kHz scale. `source_*` are the corresponding positions
/// in the original recording (also milliseconds).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TimePiece {
    pub encoded_start_ms: f64,
    pub encoded_end_ms: f64,
    pub source_start_ms: f64,
    pub source_end_ms: f64,
}

impl TimePiece {
    pub(crate) fn new(
        encoded_start_ms: f64,
        encoded_end_ms: f64,
        source_start_ms: f64,
        source_end_ms: f64,
    ) -> Self {
        // Reject inverted/NaN bounds at construction. Such values can only come
        // from a broken VAD timestamp and must never make the mapping go
        // backwards.
        let encoded_start_ms = if encoded_start_ms.is_finite() {
            encoded_start_ms.max(0.0)
        } else {
            0.0
        };
        let encoded_end_ms = if encoded_end_ms.is_finite() {
            encoded_end_ms.max(encoded_start_ms)
        } else {
            encoded_start_ms
        };
        let source_start_ms = if source_start_ms.is_finite() {
            source_start_ms.max(0.0)
        } else {
            0.0
        };
        let source_end_ms = if source_end_ms.is_finite() {
            source_end_ms.max(source_start_ms)
        } else {
            source_start_ms
        };
        Self {
            encoded_start_ms,
            encoded_end_ms,
            source_start_ms,
            source_end_ms,
        }
    }
}

/// Ordered pieces that make up one uploaded chunk.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct ChunkTimeline {
    pieces: Vec<TimePiece>,
}

impl ChunkTimeline {
    pub(crate) fn new(mut pieces: Vec<TimePiece>) -> Self {
        pieces.sort_by(|a, b| {
            a.encoded_start_ms
                .partial_cmp(&b.encoded_start_ms)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Self { pieces }
    }

    pub(crate) fn from_single(
        samples_len: usize,
        source_start_ms: f64,
        source_end_ms: f64,
    ) -> Self {
        let encoded_end = samples_len as f64 * 1000.0 / ENCODED_SAMPLE_RATE;
        Self::new(vec![TimePiece::new(
            0.0,
            encoded_end,
            source_start_ms,
            source_end_ms,
        )])
    }

    pub(crate) fn pieces(&self) -> &[TimePiece] {
        &self.pieces
    }

    /// Length of the uploaded chunk in provider milliseconds.
    pub(crate) fn encoded_duration_ms(&self) -> f64 {
        self.pieces.last().map(|p| p.encoded_end_ms).unwrap_or(0.0)
    }

    /// First and last original speech timestamps covered by this chunk.
    /// Used for text-only results (providers that do not return utterances)
    /// instead of the old, gap-inflated `chunk.end_timestamp_ms`.
    pub(crate) fn source_span(&self) -> (f64, f64) {
        match (self.pieces.first(), self.pieces.last()) {
            (Some(first), Some(last)) => (first.source_start_ms, last.source_end_ms),
            _ => (0.0, 0.0),
        }
    }

    /// Map a provider-reported offset (ms in the uploaded chunk) back to the
    /// original recording timeline. Offsets inside a synthetic 50 ms gap are
    /// linearly distributed across the original silence between the two
    /// pieces; offsets after the last piece clamp to its end.
    pub(crate) fn map_ms(&self, offset_ms: f64) -> f64 {
        let Some(first) = self.pieces.first() else {
            return 0.0;
        };
        if self.pieces.is_empty() {
            return 0.0;
        }
        if offset_ms.is_nan() {
            return first.source_start_ms;
        }
        // Negative offsets cannot exist in a provider response; clamp before
        // the first piece to its source start.
        let t = offset_ms.max(0.0);

        for (i, piece) in self.pieces.iter().enumerate() {
            if t < piece.encoded_start_ms {
                if i == 0 {
                    let delta = piece.encoded_start_ms - t;
                    return (piece.source_start_ms - delta).max(0.0);
                }
                let prev = &self.pieces[i - 1];
                let gap = piece.encoded_start_ms - prev.encoded_end_ms;
                if gap > 0.0 {
                    let frac = ((t - prev.encoded_end_ms) / gap).clamp(0.0, 1.0);
                    return prev.source_end_ms
                        + frac * (piece.source_start_ms - prev.source_end_ms);
                }
                return piece.source_start_ms;
            }
            if t <= piece.encoded_end_ms {
                let span = piece.encoded_end_ms - piece.encoded_start_ms;
                if span <= 0.0 {
                    return piece.source_start_ms;
                }
                let frac = ((t - piece.encoded_start_ms) / span).clamp(0.0, 1.0);
                return piece.source_start_ms
                    + frac * (piece.source_end_ms - piece.source_start_ms);
            }
            let is_last = i + 1 == self.pieces.len();
            if is_last {
                // Anything beyond the compressed end is not real speech. Clamp
                // to the last valid original position rather than extrapolate
                // into audio that was never part of this chunk.
                return piece.source_end_ms;
            }
        }
        self.pieces.last().map(|p| p.source_end_ms).unwrap_or(0.0)
    }

    /// Map an utterance range to original time, guaranteeing
    /// `0 <= start <= end <= source_duration_ms`.
    pub(crate) fn map_range(
        &self,
        raw_start_ms: f64,
        raw_end_ms: f64,
        source_duration_ms: f64,
    ) -> (f64, f64) {
        let limit = if source_duration_ms.is_finite() {
            source_duration_ms.max(0.0)
        } else {
            0.0
        };
        let encoded_end = self.encoded_duration_ms().max(0.0);
        let clamp_encoded = |v: f64| -> f64 {
            if v.is_finite() {
                v.clamp(0.0, encoded_end)
            } else {
                0.0
            }
        };
        let mut start = self.map_ms(clamp_encoded(raw_start_ms));
        let mut end = self.map_ms(clamp_encoded(raw_end_ms));
        start = if start.is_finite() {
            start.clamp(0.0, limit)
        } else {
            0.0
        };
        end = if end.is_finite() {
            end.clamp(0.0, limit)
        } else {
            0.0
        };
        if end < start {
            // Malformed upstream range (end before start, missing end_ms=0):
            // keep the sentence but never emit a negative interval.
            end = start;
        }
        (start, end)
    }
}

/// Convert provider utterances (in chunk-compressed time) into transcript
/// entries on the original timeline. Text and speaker are preserved verbatim;
/// empty texts are skipped exactly as before.
pub(crate) fn map_utterances(
    timeline: &ChunkTimeline,
    utterances: &[TranscriptUtterance],
    source_duration_ms: f64,
) -> Vec<TranscriptEntry> {
    let mut entries = Vec::new();
    for utterance in utterances {
        let text = utterance.text.trim().to_string();
        if text.is_empty() {
            continue;
        }
        let (start_ms, end_ms) = timeline.map_range(
            utterance.start_ms as f64,
            utterance.end_ms as f64,
            source_duration_ms,
        );
        entries.push(TranscriptEntry {
            text,
            start_ms,
            end_ms,
            speaker: utterance.speaker.clone(),
        });
    }
    entries
}

/// Sort entries by start time while preserving stable order for equal starts.
/// Overlapping speakers are never merged or removed.
pub(crate) fn sort_entries(entries: &mut [TranscriptEntry]) {
    entries.sort_by(|a, b| {
        a.start_ms
            .partial_cmp(&b.start_ms)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

/// Verify the invariants the save/export path relies on. Returns Err with the
/// offending index so callers/tests can diagnose it.
pub(crate) fn validate_entries(
    entries: &[TranscriptEntry],
    source_duration_ms: f64,
) -> Result<(), String> {
    let limit = source_duration_ms.max(0.0) + 0.001;
    let mut previous_start = f64::NEG_INFINITY;
    for (index, entry) in entries.iter().enumerate() {
        if !entry.start_ms.is_finite() || !entry.end_ms.is_finite() {
            return Err(format!("entry {index}: non-finite timestamp"));
        }
        if entry.start_ms < -0.001 || entry.end_ms > limit {
            return Err(format!(
                "entry {index}: out of audio range [{} , {}]",
                entry.start_ms, entry.end_ms
            ));
        }
        if entry.end_ms + 0.001 < entry.start_ms {
            return Err(format!(
                "entry {index}: end {} < start {}",
                entry.end_ms, entry.start_ms
            ));
        }
        if entry.start_ms + 0.001 < previous_start {
            return Err(format!(
                "entry {index}: start {} is before previous start {}",
                entry.start_ms, previous_start
            ));
        }
        previous_start = entry.start_ms;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utterance(text: &str, start_ms: i64, end_ms: i64, speaker: &str) -> TranscriptUtterance {
        TranscriptUtterance {
            text: text.to_string(),
            start_ms,
            end_ms,
            speaker: speaker.to_string(),
        }
    }

    /// 2 s speech at 1..3 s, a real 27 s pause, then 2 s speech at 30..32 s.
    /// The uploaded chunk is compressed to 2000 + 50 + 2000 = 4050 ms.
    fn long_silence_timeline() -> ChunkTimeline {
        ChunkTimeline::new(vec![
            TimePiece::new(0.0, 2000.0, 1000.0, 3000.0),
            TimePiece::new(2050.0, 4050.0, 30000.0, 32000.0),
        ])
    }

    #[test]
    fn known_long_silence_maps_compressed_offsets_to_exact_original_times() {
        let timeline = long_silence_timeline();
        assert_eq!(timeline.encoded_duration_ms(), 4050.0);
        assert_eq!(timeline.map_ms(0.0), 1000.0);
        assert_eq!(timeline.map_ms(1000.0), 2000.0);
        // Boundary of the first piece stays at the first piece's source end.
        assert_eq!(timeline.map_ms(2000.0), 3000.0);
        // The synthetic 50 ms gap covers the real 27 s pause.
        assert_eq!(timeline.map_ms(2025.0), 16500.0);
        assert_eq!(timeline.map_ms(2050.0), 30000.0);
        assert_eq!(timeline.map_ms(3050.0), 31000.0);
        assert_eq!(timeline.map_ms(4050.0), 32000.0);
        // Past the compressed end: clamp to the last original speech end.
        assert_eq!(timeline.map_ms(4051.0), 32000.0);
        assert_eq!(timeline.map_ms(999_999.0), 32000.0);
    }

    #[test]
    fn cross_segment_sentence_maps_start_and_end_across_the_original_pause() {
        let timeline = long_silence_timeline();
        let entries = map_utterances(
            &timeline,
            &[utterance("跨过整段停顿的句子", 1500, 3050, "1")],
            32_000.0,
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].start_ms, 2500.0);
        assert_eq!(entries[0].end_ms, 31000.0);
        assert_eq!(entries[0].speaker, "1");
        assert!(validate_entries(&entries, 32_000.0).is_ok());
    }

    #[test]
    fn overlapping_speakers_are_all_kept_and_time_is_stable() {
        let timeline = ChunkTimeline::from_single(16_000 * 12, 0.0, 12_000.0);
        let utterances = vec![
            utterance("甲", 0, 5000, "1"),
            utterance("乙", 4000, 9000, "2"),
            utterance("丙", 8500, 12_500, "1"),
        ];
        let mut entries = map_utterances(&timeline, &utterances, 12_000.0);
        sort_entries(&mut entries);

        assert_eq!(entries.len(), 3, "重叠说话人的内容不能被丢掉");
        assert_eq!(
            entries.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
            vec!["甲", "乙", "丙"]
        );
        assert_eq!(
            entries
                .iter()
                .map(|e| e.speaker.as_str())
                .collect::<Vec<_>>(),
            vec!["1", "2", "1"]
        );
        // Overlap is preserved, not "fixed" by shifting a start behind the
        // previous end (the old code did `start.max(last_end)`).
        assert_eq!(entries[0].end_ms, 5000.0);
        assert_eq!(entries[1].start_ms, 4000.0);
        assert_eq!(entries[1].end_ms, 9000.0);
        assert_eq!(entries[2].start_ms, 8500.0);
        // End beyond the audio duration is clamped, never dropped.
        assert_eq!(entries[2].end_ms, 12_000.0);
        assert!(validate_entries(&entries, 12_000.0).is_ok());
    }

    #[test]
    fn abnormal_offsets_are_clamped_and_never_invert() {
        let timeline = long_silence_timeline();
        let utterances = vec![
            utterance("负数起点", -5000, 1000, "1"),
            utterance("结束早于开始", 3000, 1000, "2"),
            utterance("超过末尾", 3900, 99_999, "1"),
            utterance("", 0, 100, ""),
        ];
        let mut entries = map_utterances(&timeline, &utterances, 32_000.0);
        sort_entries(&mut entries);

        assert_eq!(entries.len(), 3);
        for entry in &entries {
            assert!(entry.start_ms >= 0.0);
            assert!(entry.end_ms >= entry.start_ms);
            assert!(entry.end_ms <= 32_000.0);
        }
        // "结束早于开始" collapses to a valid zero-length interval instead of
        // writing end < start.

        let reversed = entries.iter().find(|e| e.text == "结束早于开始").unwrap();
        assert_eq!(reversed.end_ms, reversed.start_ms);
        // The out-of-range end clamps to the last mapped original position.
        let beyond = entries.iter().find(|e| e.text == "超过末尾").unwrap();
        assert_eq!(beyond.end_ms, 32_000.0);
        assert!(validate_entries(&entries, 32_000.0).is_ok());
    }

    #[test]
    fn last_chunk_clamps_to_its_last_piece_not_the_full_recording() {
        // Audio is 60 s long but the last chunk only covers speech ending at
        // 42 s. A bogus provider end offset must not map to 60 s.
        let timeline = ChunkTimeline::new(vec![
            TimePiece::new(0.0, 1000.0, 30_000.0, 31_000.0),
            TimePiece::new(1020.0, 2020.0, 41_000.0, 42_000.0),
        ]);
        assert_eq!(
            timeline.map_range(0.0, 5000.0, 60_000.0),
            (30_000.0, 42_000.0)
        );
        assert_eq!(timeline.source_span(), (30_000.0, 42_000.0));
    }

    #[test]
    fn text_only_chunk_bounds_use_mapped_source_span_not_inflated_end() {
        // Before this fix the merged chunk carried `end_timestamp_ms` = start
        // of the *next* VAD segment, so a text-only result covered the whole
        // drop plus the trailing silence. The source span is the real speech.
        let timeline = long_silence_timeline();
        assert_eq!(timeline.source_span(), (1000.0, 32000.0));
        let (start, end) = timeline.map_range(0.0, timeline.encoded_duration_ms(), 60_000.0);
        assert_eq!((start, end), (1000.0, 32000.0));
    }

    #[test]
    fn split_piece_scales_when_source_sample_rate_differs_from_16k() {
        // 48 kHz source: a 2 s source interval encoded as 6 s of 16 kHz-scale
        // provider offsets (since encode_wav_16k mislabels it as 16 kHz). The
        // mapping must still return the original time.
        let timeline = ChunkTimeline::new(vec![TimePiece::new(0.0, 6000.0, 10_000.0, 12_000.0)]);
        assert_eq!(timeline.map_ms(0.0), 10_000.0);
        assert_eq!(timeline.map_ms(3000.0), 11_000.0);
        assert_eq!(timeline.map_ms(6000.0), 12_000.0);
    }
}
