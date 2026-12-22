import type { Language } from '../languages'

/** 用户中心页文案：积分余额、信息区、反馈。 */
export interface AccountMessages {
  accTitle: string
  accCredits: string
  accInfo: string
  accFeedback: string
  accFeedbackPlaceholder: string
  accScreenshotAttached: string
  /** 截图文件选择框前的标注「附加截图」（与日志附件区分） */
  accScreenshotAttach: string
  /** 「附加日志文件…」按钮：打开定位到日志目录的文件对话框，多选 .log */
  accAttachLogs: string
  /** 反馈卡：一键打开日志所在文件夹 */
  accOpenLogFolder: string
  /** 用户中心顶部客服提示（后面跟可点击的邮箱） */
  accSupportHint: string
  /** 用户中心横幅补充：也可走本页意见反馈，采纳至少送 20 积分 */
  accSupportFeedbackHint: string
  /** 邮箱已复制到剪贴板的提示，{email} 会被替换 */
  accSupportCopied: string
  accDiagAttach: string
  /** 日志附加范围下拉：最近 1 次运行 */
  accDiagRange1: string
  /** 日志附加范围下拉：最近 2 次运行 */
  accDiagRange2: string
  /** 日志附加范围下拉：最近 5 次运行 */
  accDiagRange5: string
  /** 日志附加范围下拉：最近一天 */
  accDiagRangeDay: string
  /** 诊断日志范围：最近一次录音期间（2026-10-16，C3） */
  accDiagRangeRecording: string
  accContact: string
  /** 反馈页：留邮箱的说明（用户 2026-10-02 要求只收邮箱 + 说明奖励） */
  accContactHint: string
  accSubmit: string
  accLogHint: string
  accFeedbackEmpty: string
  accFeedbackSent: string
  accFeedbackFailed: string
  accRefresh: string
  accRefreshed: string
  accRemoteTitle: string
  accRemoteUrl: string
  accRemoteKey: string
  accRemoteEnable: string
  accRemoteTest: string
  accRemoteTesting: string
  accRemoteSaved: string
  accRemoteSaveFailed: string
  /** P0-1: stable credential-storage error codes (five-language friendly messages) */
  accRemoteErrLicenseConflict: string
  accRemoteErrCredentialWriteFailed: string
  accRemoteErrCredentialReadbackFailed: string
  accRemoteErrCredentialMigrationFailed: string
  accRemoteErrCredentialReadFailed: string
  accRemoteErrRemoteConfigSaveFailed: string
  accRemoteErrRegistrationSuperseded: string
  accRemoteErrRegistrationLicenseSaveFailed: string
  accRemoteErrCredentialCleanupPending: string
  accRemoteErrCredentialRollbackFailed: string
  accRemoteErrUnknown: string
  accRemoteStorageConflictTitle: string
  accRemoteStorageConflictBody: string
  accRemoteStorageFailureTitle: string
  accRemoteStorageFailureReadBody: string
  accRemoteStorageFailureSaveBody: string
  accRemoteStorageFailureUnavailableBody: string
  accRemoteStorageCleanupTitle: string
  accRemoteStorageCleanupBody: string
  accRemoteNeedKey: string
  accRemoteNeedUrl: string
  accRemoteOnline: string
  accRemoteOffline: string
  accRemoteTestOk: string
  accRemoteTestFailed: string
  /** 服务器在线、但流式识别通道（wss 握手）不可用（2026-09-22 新增，两段式测试连接） */
  accStreamingUnavailable: string
  accRemoteAutoSaved: string
  /** 开关说明：不承诺关闭已建立的会话或改变翻译回落规则 */
  accRemoteToggleHint: string
  accModelsTitle: string
  accModelsHint: string
  accModelKindAsr: string
  accModelKindTranslate: string
  accModelKindSummary: string
  accModelKindTts: string
  accModeStreaming: string
  accModeBatch: string
  accSpeedTitle: string
  accSpeedRun: string
  accSpeedRunAll: string
  accSpeedTest: string
  accSpeedRunning: string
  accSpeedColModel: string
  accSpeedColLatency: string
  accSpeedHint: string
  accBillingTitle: string
  accBillingHint: string
  accRedeemTitle: string
  accRedeemPlaceholder: string
  accRedeemBtn: string
  accRedeemSuccess: string
  accRegisterBtn: string
  accRegisterSuccess: string
  accLowBalance: string
  accLedgerTitle: string
  accLedgerEmpty: string
  /** 只读服务器状态行：「服务器：」前缀 */
  accServerLabel: string
  /** 服务器地址旁的「默认」标注（使用内置地址时） */
  accServerDefaultBadge: string
  /** 服务器地址编辑按钮（铅笔）的悬浮提示 */
  accEditEndpoint: string
  /** 服务器地址编辑框下方提示：留空保存即恢复默认 */
  accEndpointEmptyHint: string
  /** 连接测试成功状态行「✓ 已连接」 */
  accConnected: string
  /** 测试成功后的按钮文案「重新测试」 */
  accRetest: string
  /** 失败后的按钮文案「重试」 */
  accRetry: string
  /** 领取积分主按钮「免费领取 100 积分（90 天内有效）」 */
  accClaimBtn: string
  /** 领取按钮副文案。
   *  ⚠️ 文案里的时长是**按生产库真实单价实算**的（系数 2.0x：文件转写 6.3h / 实时流式 5.0h），
   *  不是估算值。**改单价系数就必须回来改这里**，否则是不实宣传。
   *  依据与算式见 ~/vox/营销-赠送额度.md（该文件含复核脚本）。 */
  accClaimDesc: string
  accClaiming: string
  /** 新设备领取成功「✓ 已激活，已赠送 {credits} 积分」 */
  accClaimOk: string
  /** 老设备（is_new=false）「✓ 已恢复你的账号」 */
  accClaimRestored: string
  /** 账户页成功态附加提示：保存授权码 */
  accClaimSaveHint: string
  /** 领取成功态：授权码明文展示行的小标签 */
  accClaimLicenseLabel: string
  accClaimFailed: string
  /** 领取成功态：当前积分余额行 */
  accClaimBalance: string
  /** 领取成功态：官网（发卡站）链接前的说明文字 */
  accClaimWebsiteHint: string
  /** 任务消耗时间列的悬浮说明（时间跨度口径：首笔~末笔消费；末笔才是结算时间） */
  accTaskTimeSpanHint: string
  /** 积分余额卡下方的小字提示：赠送积分每设备限领一次、90 天有效 */
  accGiftNote: string
  /** 官网卡片标题 */
  accWebsite: string
  /** 官网卡片说明（购买充值卡、充值积分） */
  accWebsiteHint: string
  /** 积分余额卡内官网链接行的说明段「购买充值卡充值积分」（官网卡片已并入余额卡） */
  accWebsitePromo: string
  /** 授权码卡：换机恢复、遗失协助与本地数据边界 */
  accLicenseMigrationTitle: string
  accLicenseMigrationRestore: string
  accLicenseMigrationSupport: string
  accLicenseMigrationLocal: string
}

export const ACCOUNT_MESSAGES: Record<Language, AccountMessages> = {
  en: {
    accTitle: 'Account',
    accCredits: 'Credits balance',
    accInfo: 'Messages',
    accFeedback: 'Feedback',
    accFeedbackPlaceholder: 'Describe the problem or suggestion…',
    accScreenshotAttached: 'Screenshot attached',
    accScreenshotAttach: 'Attach screenshot',
    accAttachLogs: 'Attach log files…',
    accOpenLogFolder: 'Open log folder',
    accSupportHint: 'Need help? Contact us at',
    accSupportFeedbackHint: 'You can also use the Feedback section on this page — if your report leads to a fix, we will add at least 20 extra credits.',
    accSupportCopied: 'Copied {email} — send us an email any time',
    accDiagAttach: 'Attach diagnostic logs (optional, metadata only)',
    accDiagRange1: 'Last run',
    accDiagRange2: 'Last 2 runs',
    accDiagRange5: 'Last 5 runs',
    accDiagRangeDay: 'Last 24 hours',
    accDiagRangeRecording: 'Last recording session (logs)',
    accContact: 'Your email',
    accContactHint: 'Please leave your email — it is the only way we can reply, and accepted issues earn at least 20 bonus credits.',
    accSubmit: 'Submit',
    accLogHint: 'Logs are not attached unless you tick this box. When enabled, the selected app logs and manually chosen log files are sanitized and limited to metadata such as model, timing, length and error category — transcript and translation text is not included. Uncheck it to send your report without logs.',
    accFeedbackEmpty: 'Please enter feedback content',
    accFeedbackSent: 'Feedback sent, thanks!',
    accFeedbackFailed: 'Failed to send: {error}',
    accRefresh: 'Refresh',
    accRefreshed: 'Refreshed',
    accRemoteTitle: 'Remote service',
    accRemoteUrl: 'Server address',
    accRemoteKey: 'License (authorization code)',
    accRemoteEnable: 'Enable remote service',
    accRemoteTest: 'Test connection',
    accRemoteTesting: 'Testing…',
    accRemoteSaved: 'Saved',
    accRemoteSaveFailed: 'Save failed: {error}',
    accRemoteErrLicenseConflict: "A different license credential is stored. Both copies were kept and the cloud service is paused. Re-save the current account's license code and verify the old plaintext copy.",
    accRemoteErrCredentialWriteFailed: 'Could not write the license credential to the system credential store. The existing credential/plaintext copy was preserved, so the account switch cannot be confirmed.',
    accRemoteErrCredentialReadbackFailed: 'Could not read the license credential back after saving, so the save is not verified. The existing credential/plaintext copy was preserved.',
    accRemoteErrCredentialMigrationFailed: 'Could not safely migrate the old plaintext license credential. It was preserved — please re-save your license code.',
    accRemoteErrCredentialReadFailed: 'Could not read the stored license credential. The existing credential/plaintext copy was preserved, so the account switch cannot be confirmed.',
    accRemoteErrRemoteConfigSaveFailed: 'Saving the remote service configuration failed. Please try again.',
    accRemoteErrRegistrationSuperseded: 'A newer request or account change took precedence. Check your current account before trying again.',
    accRemoteErrRegistrationLicenseSaveFailed: 'The license was issued, but saving it failed. Save it again here to verify it is stored.',
    accRemoteErrCredentialCleanupPending: 'The new license was saved and verified; the account switch is confirmed. Only cleanup of an old local license file or conflict marker is still pending — it will be retried automatically on the next start.',
    accRemoteErrCredentialRollbackFailed: 'Automatic restore of the previous license could not be verified. Cloud requests are paused; the existing credential and conflict marker were retained for review. Check credential storage and re-save the current account license.',
    accRemoteErrUnknown: 'Saving the remote configuration failed. Check the credential status in the remote service card and try again.',
    accRemoteStorageConflictTitle: 'Credential storage conflict — cloud service paused',
    accRemoteStorageConflictBody: "Two different license copies were found and both were kept. The cloud service stays paused until this is resolved: re-save the current account's license code and verify the old plaintext copy.",
    accRemoteStorageFailureTitle: 'Could not verify the saved license credential',
    accRemoteStorageFailureReadBody: 'The saved credential could not be read, so we cannot confirm whether the account switch took effect. The existing credential/plaintext copy was preserved.',
    accRemoteStorageFailureSaveBody: 'The credential could not be saved or verified, so we cannot confirm whether the account switch took effect. The existing credential/plaintext copy was preserved.',
    accRemoteStorageFailureUnavailableBody: 'Credential storage status is unavailable, so we cannot confirm which account is active. The existing credential/plaintext copy was preserved.',
    accRemoteStorageCleanupTitle: 'License saved and verified — old-file cleanup pending',
    accRemoteStorageCleanupBody: 'The new license was saved and read back successfully; the account switch is confirmed. An old local plaintext license file or conflict marker could not be removed yet. Cleanup will be retried automatically on the next start.',
    accRemoteNeedKey: 'Enter a license first to test connection',
    accRemoteNeedUrl: 'Enter a server address first',
    accRemoteOnline: 'Online',
    accRemoteOffline: 'Offline',
    accRemoteTestOk: 'Connected',
    accRemoteTestFailed: 'Connection failed. Check the address and your network.',
    accStreamingUnavailable: 'Streaming unavailable',
    accRemoteAutoSaved: 'Changes are saved automatically',
    accRemoteToggleHint: 'Established remote ASR sessions are not forcibly closed; translation follows the existing fallback rules.',
    accModelsTitle: 'Available models',
    accModelsHint: 'Model choices are made where each feature is used (recording dialog / translation page / summary).',
    accModelKindAsr: 'Speech Recognition',
    accModelKindTranslate: 'Translate',
    accModelKindSummary: 'Summary',
    accModelKindTts: 'TTS',
    accModeStreaming: 'Streaming',
    accModeBatch: 'File',
    accSpeedTitle: 'Model speed test',
    accSpeedRun: 'Run speed test',
    accSpeedRunAll: 'Test all models',
    accSpeedTest: 'Test',
    accSpeedRunning: 'Testing…',
    accSpeedColModel: 'Model',
    accSpeedColLatency: 'Latency',
    accSpeedHint: 'Measures round-trip latency only (no quality evaluation, no credits charged).',
    accBillingTitle: 'Credits usage',
    accBillingHint: 'Credits are charged on the gateway per model price × usage: speech recognition per minute, LLM per token, TTS per char.',
    accRedeemTitle: 'Redeem code',
    accRedeemPlaceholder: 'Enter redemption code',
    accRedeemBtn: 'Redeem',
    accRedeemSuccess: 'Redeemed +{added} credits',
    accRegisterBtn: 'Get 100 credits',
    accRegisterSuccess: 'Registered, balance {credits} credits',
    accLowBalance: 'Low balance ({credits} left), please top up',
    accLedgerTitle: 'Credit history',
    accLedgerEmpty: 'No records yet',
    accServerLabel: 'Server: ',
    accServerDefaultBadge: 'Default',
    accEditEndpoint: 'Edit server address',
    accEndpointEmptyHint: 'Leave empty and save to restore the built-in default address.',
    accConnected: 'Connected',
    accRetest: 'Retest',
    accRetry: 'Retry',
    accClaimBtn: 'Claim 100 free credits',
    // ⚠️ 「90 days」是必写项：Phase 1 没有邮箱/手机号，无法在到期前提醒用户，
    //    所以领取处必须明示有效期（见 PHASE_0_1_IMPLEMENTATION_PLAN.md 修正 4）。
    accClaimDesc: 'Register this device to get 100 credits free (valid for 90 days). This build is still being polished — if something breaks, please tell us. Accepted issues earn you at least 20 more credits.',
    accClaiming: 'Claiming…',
    accClaimOk: 'Activated — {credits} credits granted',
    accClaimRestored: 'Your account has been restored',
    accClaimSaveHint: 'Take a screenshot or copy and save your license — you will need it to restore your credits on another computer.',
    accClaimLicenseLabel: 'Your license (auto-filled and active)',
    accClaimFailed: 'Claim failed: {error}',
    accClaimBalance: 'Current balance: {credits} credits',
    accClaimWebsiteHint: 'Official website — buy top-up cards to recharge your credits:',
    accTaskTimeSpanHint: 'Time span of this task: first charge → last charge (local time). Speech recognition is billed after the recording ends, so the last charge can be much later than the first.',
    accGiftNote: 'Gifted credits can only be claimed once per computer device and are valid for 90 days.',
    accWebsite: 'Official website',
    accWebsiteHint: 'Buy top-up cards to recharge your credits:',
    accWebsitePromo: 'Buy top-up cards to recharge credits',
    accLicenseMigrationTitle: 'Moving to a new computer?',
    accLicenseMigrationRestore: 'Use your original license on the new computer to restore your remote account and credits.',
    accLicenseMigrationSupport: 'If your license is lost or you need migration help, contact {email}.',
    accLicenseMigrationLocal: 'Local recordings, history, models, and settings do not move with your license.',
  },
  zh: {
    accTitle: '用户中心',
    accCredits: '积分余额',
    accInfo: '信息发布',
    accFeedback: '意见反馈',
    accFeedbackPlaceholder: '描述问题或建议…',
    accScreenshotAttached: '已附加截图',
    accScreenshotAttach: '附加截图',
    accAttachLogs: '附加日志文件…',
    accOpenLogFolder: '打开日志文件夹',
    accSupportHint: '遇到问题请联系',
    accSupportFeedbackHint: '也可以在本页「意见反馈」区域反馈，问题被采纳后会额外赠送至少 20 积分。',
    accSupportCopied: '已复制 {email}，欢迎随时邮件联系',
    accDiagAttach: '附加诊断日志（可选，仅元数据）',
    accDiagRange1: '最近 1 次运行',
    accDiagRange2: '最近 2 次运行',
    accDiagRange5: '最近 5 次运行',
    accDiagRangeDay: '最近一天',
    accDiagRangeRecording: '最近一次录音期间（日志）',
    accContact: '你的邮箱',
    accContactHint: '请留下邮箱 —— 这是我们回复你的唯一方式；问题被采纳后会额外赠送至少 20 积分。',
    accSubmit: '提交',
    accLogHint: '默认不附加日志。勾选后才会附上所设范围的运行日志与手动选择的日志文件；内容会脱敏，仅含模型、耗时、长度与错误类别等元数据，不含转写或翻译正文。不想发送日志请保持不勾选。',
    accFeedbackEmpty: '请输入反馈内容',
    accFeedbackSent: '反馈已提交，感谢！',
    accFeedbackFailed: '提交失败：{error}',
    accRefresh: '刷新',
    accRefreshed: '已刷新',
    accRemoteTitle: '远程服务',
    accRemoteUrl: '服务器地址',
    accRemoteKey: '授权码',
    accRemoteEnable: '启用远程服务',
    accRemoteTest: '测试连接',
    accRemoteTesting: '检测中…',
    accRemoteSaved: '已保存',
    accRemoteSaveFailed: '保存失败：{error}',
    accRemoteErrLicenseConflict: '检测到另一份不同的授权码，已保留两份凭据并暂停云端服务。请重新保存当前账号的授权码，并核实旧的明文副本。',
    accRemoteErrCredentialWriteFailed: '授权码未能写入系统凭据存储。现有凭据/明文副本已保留，暂时无法确认账号切换。',
    accRemoteErrCredentialReadbackFailed: '保存后未能回读授权码，无法验证保存结果。现有凭据/明文副本已保留。',
    accRemoteErrCredentialMigrationFailed: '旧明文授权码未能安全迁移，已保留原凭据。请重新保存授权码。',
    accRemoteErrCredentialReadFailed: '未能读取已保存的授权码。现有凭据/明文副本已保留，暂时无法确认账号切换。',
    accRemoteErrRemoteConfigSaveFailed: '远程服务配置保存失败，请重试。',
    accRemoteErrRegistrationSuperseded: '已有更新的请求或账号变更，本次结果已忽略。请核对当前账号后再试。',
    accRemoteErrRegistrationLicenseSaveFailed: '授权码已发放，但保存失败。请在此重新保存以确认已写入。',
    accRemoteErrCredentialCleanupPending: '新授权码已保存并回读验证，账号切换已确认。仅旧的本地授权码文件或冲突标记尚未清理，将在下次启动时自动重试。',
    accRemoteErrCredentialRollbackFailed: '未能验证自动恢复旧授权码的结果。云端请求已暂停，现有凭据与冲突标记已保留供核查。请核实凭据存储后重新保存当前账号的授权码。',
    accRemoteErrUnknown: '远程配置保存失败，请在远程服务卡片查看凭据状态后重试。',
    accRemoteStorageConflictTitle: '凭据存储冲突，云端服务已暂停',
    accRemoteStorageConflictBody: '检测到两份不同的授权码，已全部保留。解决前云端服务保持暂停：请重新保存当前账号的授权码，并核实旧的明文副本。',
    accRemoteStorageFailureTitle: '无法验证已保存的授权码',
    accRemoteStorageFailureReadBody: '未能读取已保存的凭据，无法确认当前账号是否已切换。现有凭据/明文副本已保留。',
    accRemoteStorageFailureSaveBody: '未能保存或验证授权码，无法确认当前账号是否已切换。现有凭据/明文副本已保留。',
    accRemoteStorageFailureUnavailableBody: '凭据存储状态不可用，无法确认当前账号是否已切换。现有凭据/明文副本已保留。',
    accRemoteStorageCleanupTitle: '授权码已保存并验证，旧文件待清理',
    accRemoteStorageCleanupBody: '新授权码已保存并回读成功，账号切换已确认。旧的本地明文授权码文件或冲突标记尚未移除，将在下次启动时自动重试清理。',
    accRemoteNeedKey: '请先填写授权码再测试连接',
    accRemoteNeedUrl: '请先填写服务器地址',
    accRemoteOnline: '在线',
    accRemoteOffline: '离线',
    accRemoteTestOk: '连接成功',
    accRemoteTestFailed: '连接失败，请检查服务器地址和网络',
    accStreamingUnavailable: '流式识别不可用',
    accRemoteAutoSaved: '修改会自动保存',
    accRemoteToggleHint: '不强制关闭已建立的远程 ASR 会话；翻译按现有回落规则。',
    accModelsTitle: '可用模型',
    accModelsHint: '模型选择请到各功能使用处进行（录制对话框 / 翻译页 / 会议总结）。',
    accModelKindAsr: '语音识别',
    accModelKindTranslate: '翻译',
    accModelKindSummary: '总结',
    accModelKindTts: 'TTS',
    accModeStreaming: '流式',
    accModeBatch: '文件',
    accSpeedTitle: '模型测速',
    accSpeedRun: '开始测速',
    accSpeedRunAll: '全部测速',
    accSpeedTest: '测速',
    accSpeedRunning: '测速中…',
    accSpeedColModel: '模型',
    accSpeedColLatency: '延迟',
    accSpeedHint: '仅测往返延迟（不做质量评估，不扣积分）。',
    accBillingTitle: '积分使用',
    accBillingHint: '积分在网关按「模型单价 × 用量」计费：语音识别按分钟、LLM 按 token、TTS 按字符。',
    accRedeemTitle: '充值 / 兑换',
    accRedeemPlaceholder: '输入兑换码',
    accRedeemBtn: '兑换',
    accRedeemSuccess: '兑换成功，到账 +{added} 积分',
    accRegisterBtn: '领取 100 积分',
    accRegisterSuccess: '已领取，当前 {credits} 积分',
    accLowBalance: '积分不足（剩余 {credits}），请及时充值',
    accLedgerTitle: '积分明细',
    accLedgerEmpty: '暂无记录',
    accServerLabel: '服务器：',
    accServerDefaultBadge: '默认',
    accEditEndpoint: '编辑服务器地址',
    accEndpointEmptyHint: '留空并保存，即恢复内置默认地址。',
    accConnected: '已连接',
    accRetest: '重新测试',
    accRetry: '重试',
    accClaimBtn: '免费领取 100 积分',
    // ⚠️ 「90 天内有效」是必写项，不是可选文案（见 PHASE_0_1_IMPLEMENTATION_PLAN.md 修正 4）
    accClaimDesc: '新设备注册即送 100 积分（90 天内有效）。这个版本还在打磨，遇到问题欢迎反馈 —— 问题被采纳，我们至少再送 20 积分。',
    accClaiming: '领取中…',
    accClaimOk: '已激活，已赠送 {credits} 积分',
    accClaimRestored: '已恢复你的账号',
    accClaimSaveHint: '建议截图或复制保存授权码，更换电脑时凭它恢复积分。',
    accClaimLicenseLabel: '你的授权码（已自动填入并生效）',
    accClaimFailed: '领取失败：{error}',
    accClaimBalance: '当前积分余额：{credits}',
    accClaimWebsiteHint: '官方网站，可购买充值卡充值积分：',
    accTaskTimeSpanHint: '时间跨度 = 该任务首笔 ~ 末笔消费的本地时间。语音识别费在录音结束后才结算，所以末笔时间可能明显晚于首笔。',
    accGiftNote: '每个电脑设备仅可领取一次赠送积分，赠送积分 90 天内有效。',
    accWebsite: '官方网站',
    accWebsiteHint: '购买充值卡、充值积分：',
    accWebsitePromo: '购买充值卡充值积分',
    accLicenseMigrationTitle: '更换电脑？',
    accLicenseMigrationRestore: '在新电脑使用原授权码，可恢复远程账号和积分。',
    accLicenseMigrationSupport: '授权码遗失或需要迁移协助，请联系 {email}。',
    accLicenseMigrationLocal: '本地录音、历史、模型和设置不随授权码迁移。',
  },
  'zh-Hant': {
    accTitle: '使用者中心',
    accCredits: '積分餘額',
    accInfo: '資訊釋出',
    accFeedback: '意見反饋',
    accFeedbackPlaceholder: '描述問題或建議…',
    accScreenshotAttached: '已附加截圖',
    accScreenshotAttach: '附加截圖',
    accAttachLogs: '附加日誌檔案…',
    accOpenLogFolder: '開啟日誌資料夾',
    accSupportHint: '遇到問題請聯絡',
    accSupportFeedbackHint: '也可以在本頁「意見回饋」區域回饋，問題被採納後會額外贈送至少 20 積分。',
    accSupportCopied: '已複製 {email}，歡迎隨時郵件聯絡',
    accDiagAttach: '附加診斷日誌（可選，僅中繼資料）',
    accDiagRange1: '最近 1 次執行',
    accDiagRange2: '最近 2 次執行',
    accDiagRange5: '最近 5 次執行',
    accDiagRangeDay: '最近一天',
    accDiagRangeRecording: '最近一次錄音期間（日誌）',
    accContact: '你的郵箱',
    accContactHint: '請留下郵箱 —— 這是我們回覆你的唯一方式；問題被採納後會額外贈送至少 20 積分。',
    accSubmit: '提交',
    accLogHint: '預設不附加日誌。勾選後才會附上所設範圍的執行日誌與手動選擇的日誌檔案；內容會脫敏，僅含模型、耗時、長度與錯誤類別等中繼資料，不含轉寫或翻譯正文。不想傳送日誌請保持不勾選。',
    accFeedbackEmpty: '請輸入反饋內容',
    accFeedbackSent: '反饋已提交，感謝！',
    accFeedbackFailed: '提交失敗：{error}',
    accRefresh: '重新整理',
    accRefreshed: '已重新整理',
    accRemoteTitle: '遠端服務',
    accRemoteUrl: '伺服器地址',
    accRemoteKey: '授權碼',
    accRemoteEnable: '啟用遠端服務',
    accRemoteTest: '測試連線',
    accRemoteTesting: '檢測中…',
    accRemoteSaved: '已儲存',
    accRemoteSaveFailed: '儲存失敗：{error}',
    accRemoteErrLicenseConflict: '偵測到另一份不同的授權碼，已保留兩份憑證並暫停雲端服務。請重新儲存目前帳號的授權碼，並核實舊的明文副本。',
    accRemoteErrCredentialWriteFailed: '授權碼未能寫入系統憑證儲存。現有憑證/明文副本已保留，暫時無法確認帳號切換。',
    accRemoteErrCredentialReadbackFailed: '儲存後未能回讀授權碼，無法驗證儲存結果。現有憑證/明文副本已保留。',
    accRemoteErrCredentialMigrationFailed: '舊明文授權碼未能安全遷移，已保留原憑證。請重新儲存授權碼。',
    accRemoteErrCredentialReadFailed: '未能讀取已儲存的授權碼。現有憑證/明文副本已保留，暫時無法確認帳號切換。',
    accRemoteErrRemoteConfigSaveFailed: '遠端服務設定儲存失敗，請重試。',
    accRemoteErrRegistrationSuperseded: '已有更新的請求或帳號變更，本次結果已略過。請確認目前帳號後再試。',
    accRemoteErrRegistrationLicenseSaveFailed: '授權碼已發放，但儲存失敗。請在此重新儲存以確認已寫入。',
    accRemoteErrCredentialCleanupPending: '新授權碼已儲存並回讀驗證，帳號切換已確認。僅舊的本機授權碼檔案或衝突標記尚未清理，將在下次啟動時自動重試。',
    accRemoteErrCredentialRollbackFailed: '未能驗證自動還原舊授權碼的結果。雲端請求已暫停，現有憑證與衝突標記已保留供核查。請核實憑證儲存後重新儲存目前帳號的授權碼。',
    accRemoteErrUnknown: '遠端設定儲存失敗，請在遠端服務卡片查看憑證狀態後重試。',
    accRemoteStorageConflictTitle: '憑證儲存衝突，雲端服務已暫停',
    accRemoteStorageConflictBody: '偵測到兩份不同的授權碼，已全部保留。解決前雲端服務維持暫停：請重新儲存目前帳號的授權碼，並核實舊的明文副本。',
    accRemoteStorageFailureTitle: '無法驗證已儲存的授權碼',
    accRemoteStorageFailureReadBody: '未能讀取已儲存的憑證，無法確認目前帳號是否已切換。現有憑證/明文副本已保留。',
    accRemoteStorageFailureSaveBody: '未能儲存或驗證授權碼，無法確認目前帳號是否已切換。現有憑證/明文副本已保留。',
    accRemoteStorageFailureUnavailableBody: '憑證儲存狀態不可用，無法確認目前帳號是否已切換。現有憑證/明文副本已保留。',
    accRemoteStorageCleanupTitle: '授權碼已儲存並驗證，舊檔案待清理',
    accRemoteStorageCleanupBody: '新授權碼已儲存並成功回讀，帳號切換已確認。舊的本機明文授權碼檔案或衝突標記尚未移除，將在下次啟動時自動重試清理。',
    accRemoteNeedKey: '請先填寫授權碼再測試連線',
    accRemoteNeedUrl: '請先填寫伺服器地址',
    accRemoteOnline: '線上',
    accRemoteOffline: '離線',
    accRemoteTestOk: '連線成功',
    accRemoteTestFailed: '連線失敗，請檢查伺服器地址和網路',
    accStreamingUnavailable: '流式識別不可用',
    accRemoteAutoSaved: '修改會自動儲存',
    accRemoteToggleHint: '不強制關閉已建立的遠端 ASR 工作階段；翻譯按現有回落規則。',
    accModelsTitle: '可用模型',
    accModelsHint: '模型選擇請到各功能使用處進行（錄製對話方塊 / 翻譯頁 / 會議總結）。',
    accModelKindAsr: '語音識別',
    accModelKindTranslate: '翻譯',
    accModelKindSummary: '總結',
    accModelKindTts: 'TTS',
    accModeStreaming: '流式',
    accModeBatch: '檔案',
    accSpeedTitle: '模型測速',
    accSpeedRun: '開始測速',
    accSpeedRunAll: '全部測速',
    accSpeedTest: '測速',
    accSpeedRunning: '測速中…',
    accSpeedColModel: '模型',
    accSpeedColLatency: '延遲',
    accSpeedHint: '僅測往返延遲（不做質量評估，不扣積分）。',
    accBillingTitle: '積分使用',
    accBillingHint: '積分在閘道器按「模型單價 × 用量」計費：語音識別按分鐘、LLM 按 token、TTS 按字元。',
    accRedeemTitle: '充值 / 兌換',
    accRedeemPlaceholder: '輸入兌換碼',
    accRedeemBtn: '兌換',
    accRedeemSuccess: '兌換成功，到賬 +{added} 積分',
    accRegisterBtn: '領取 100 積分',
    accRegisterSuccess: '已領取，當前 {credits} 積分',
    accLowBalance: '積分不足（剩餘 {credits}），請及時充值',
    accLedgerTitle: '積分明細',
    accLedgerEmpty: '暫無記錄',
    accServerLabel: '伺服器：',
    accServerDefaultBadge: '預設',
    accEditEndpoint: '編輯伺服器地址',
    accEndpointEmptyHint: '留空並儲存，即恢復內建預設地址。',
    accConnected: '已連線',
    accRetest: '重新測試',
    accRetry: '重試',
    accClaimBtn: '免費領取 100 積分',
    // ⚠️ 「90 天內有效」是必寫項，不是可選文案（見 PHASE_0_1_IMPLEMENTATION_PLAN.md 修正 4）
    accClaimDesc: '新裝置註冊即送 100 積分（90 天內有效）。這個版本還在打磨，遇到問題歡迎反饋 —— 問題被採納，我們至少再送 20 積分。',
    accClaiming: '領取中…',
    accClaimOk: '已啟用，已贈送 {credits} 積分',
    accClaimRestored: '已恢復你的賬號',
    accClaimSaveHint: '建議截圖或複製儲存授權碼，更換電腦時憑它恢復積分。',
    accClaimLicenseLabel: '你的授權碼（已自動填入並生效）',
    accClaimFailed: '領取失敗：{error}',
    accClaimBalance: '當前積分餘額：{credits}',
    accClaimWebsiteHint: '官方網站，可購買充值卡充值積分：',
    accTaskTimeSpanHint: '時間跨度 = 該任務首筆 ~ 末筆消費的本地時間。語音識別費在錄音結束後才結算，所以末筆時間可能明顯晚於首筆。',
    accGiftNote: '每個電腦裝置僅可領取一次贈送積分，贈送積分 90 天內有效。',
    accWebsite: '官方網站',
    accWebsiteHint: '購買充值卡、充值積分：',
    accWebsitePromo: '購買充值卡充值積分',
    accLicenseMigrationTitle: '更換電腦？',
    accLicenseMigrationRestore: '在新電腦使用原授權碼，可恢復遠端賬號和積分。',
    accLicenseMigrationSupport: '授權碼遺失或需要遷移協助，請聯絡 {email}。',
    accLicenseMigrationLocal: '本地錄音、歷史、模型和設定不隨授權碼遷移。',
  },
  ko: {
    accTitle: '계정',
    accCredits: '크레딧 잔액',
    accInfo: '메시지',
    accFeedback: '피드백',
    accFeedbackPlaceholder: '문제나 제안을 설명하세요…',
    accScreenshotAttached: '스크린샷 첨부됨',
    accScreenshotAttach: '스크린샷 첨부',
    accAttachLogs: '로그 파일 첨부…',
    accOpenLogFolder: '로그 폴더 열기',
    accSupportHint: '문제가 있으면 연락해 주세요',
    accSupportFeedbackHint: '이 페이지의 의견 보내기 영역에서도 피드백할 수 있으며, 채택되면 최소 20 크레딧을 추가로 드립니다.',
    accSupportCopied: '{email} 복사됨 — 언제든 메일 주세요',
    accDiagAttach: '진단 로그 첨부(선택, 메타데이터만)',
    accDiagRange1: '최근 1회 실행',
    accDiagRange2: '최근 2회 실행',
    accDiagRange5: '최근 5회 실행',
    accDiagRangeDay: '최근 24시간',
    accDiagRangeRecording: '최근 녹음 세션(로그)',
    accContact: '이메일',
    accContactHint: '이메일을 남겨주세요 — 답변드릴 수 있는 유일한 방법이며, 채택된 문제에는 최소 20 크레딧을 추가로 드립니다.',
    accSubmit: '제출',
    accLogHint: '기본적으로 로그는 첨부되지 않습니다. 체크한 경우에만 선택한 범위의 실행 로그와 직접 선택한 로그 파일을 첨부하며, 모델·소요 시간·길이·오류 유형 등 메타데이터만 포함되고 받아쓰기/번역 본문은 포함되지 않습니다. 로그를 보내지 않으려면 체크하지 마세요.',
    accFeedbackEmpty: '피드백 내용을 입력하세요',
    accFeedbackSent: '피드백이 제출되었습니다. 감사합니다!',
    accFeedbackFailed: '제출 실패: {error}',
    accRefresh: '새로고침',
    accRefreshed: '새로고침됨',
    accRemoteTitle: '원격 서비스',
    accRemoteUrl: '서버 주소',
    accRemoteKey: '라이선스(인증 코드)',
    accRemoteEnable: '원격 서비스 사용',
    accRemoteTest: '연결 테스트',
    accRemoteTesting: '테스트 중…',
    accRemoteSaved: '저장됨',
    accRemoteSaveFailed: '저장 실패: {error}',
    accRemoteErrLicenseConflict: '다른 라이선스 자격 증명이 저장되어 있습니다. 두 사본을 모두 보존했으며 클라우드 서비스가 일시 중지되었습니다. 현재 계정의 라이선스 코드를 다시 저장하고 이전 일반 텍스트 사본을 확인하세요.',
    accRemoteErrCredentialWriteFailed: '라이선스 자격 증명을 시스템 자격 증명 저장소에 쓰지 못했습니다. 기존 자격 증명/일반 텍스트 사본은 보존되었어 계정 전환을 확인할 수 없습니다.',
    accRemoteErrCredentialReadbackFailed: '저장 후 라이선스 자격 증명을 다시 읽지 못해 저장을 확인할 수 없습니다. 기존 자격 증명/일반 텍스트 사본은 보존되었습니다.',
    accRemoteErrCredentialMigrationFailed: '이전 일반 텍스트 라이선스 자격 증명을 안전하게 이전하지 못했습니다. 원본은 보존되었으니 라이선스 코드를 다시 저장하세요.',
    accRemoteErrCredentialReadFailed: '저장된 라이선스 자격 증명을 읽지 못했습니다. 기존 자격 증명/일반 텍스트 사본은 보존되었어 계정 전환을 확인할 수 없습니다.',
    accRemoteErrRemoteConfigSaveFailed: '원격 서비스 설정을 저장하지 못했습니다. 다시 시도하세요.',
    accRemoteErrRegistrationSuperseded: '새 요청 또는 계정 변경으로 이전 결과가 무시되었습니다. 현재 계정을 확인하고 다시 시도해 주세요.',
    accRemoteErrRegistrationLicenseSaveFailed: '라이선스가 발급되었지만 저장에 실패했습니다. 여기서 다시 저장해 저장 여부를 확인하세요.',
    accRemoteErrCredentialCleanupPending: '새 라이선스를 저장하고 다시 읽어 확인했습니다. 계정 전환이 확인되었습니다. 이전 로컬 라이선스 파일 또는 충돌 표시만 아직 정리되지 않았으며 다음 시작 시 자동으로 다시 시도합니다.',
    accRemoteErrCredentialRollbackFailed: '이전 라이선스의 자동 복구를 확인할 수 없습니다. 클라우드 요청이 일시 중지되었으며 기존 자격 증명과 충돌 표시가 검토용으로 보존되었습니다. 자격 증명 저장소를 확인한 후 현재 계정의 라이선스를 다시 저장하세요.',
    accRemoteErrUnknown: '원격 설정 저장에 실패했습니다. 원격 서비스 카드에서 자격 증명 상태를 확인한 후 다시 시도하세요.',
    accRemoteStorageConflictTitle: '자격 증명 저장소 충돌 — 클라우드 서비스 일시 중지됨',
    accRemoteStorageConflictBody: '서로 다른 라이선스 사본 두 개가 발견되어 모두 보존했습니다. 해결할 때까지 클라우드 서비스가 일시 중지됩니다. 현재 계정의 라이선스 코드를 다시 저장하고 이전 일반 텍스트 사본을 확인하세요.',
    accRemoteStorageFailureTitle: '저장된 라이선스 자격 증명을 확인할 수 없습니다',
    accRemoteStorageFailureReadBody: '저장된 자격 증명을 읽지 못해 계정 전환이 적용되었는지 확인할 수 없습니다. 기존 자격 증명/일반 텍스트 사본은 보존되었습니다.',
    accRemoteStorageFailureSaveBody: '자격 증명을 저장하거나 검증하지 못해 계정 전환이 적용되었는지 확인할 수 없습니다. 기존 자격 증명/일반 텍스트 사본은 보존되었습니다.',
    accRemoteStorageFailureUnavailableBody: '자격 증명 저장소 상태를 사용할 수 없어 어떤 계정이 활성인지 확인할 수 없습니다. 기존 자격 증명/일반 텍스트 사본은 보존되었습니다.',
    accRemoteStorageCleanupTitle: '라이선스 저장 및 확인됨 — 이전 파일 정리 대기',
    accRemoteStorageCleanupBody: '새 라이선스를 저장하고 다시 읽어 확인했으며 계정 전환이 확인되었습니다. 이전 로컬 일반 텍스트 라이선스 파일 또는 충돌 표시를 아직 제거하지 못했습니다. 정리는 다음 시작 시 자동으로 다시 시도됩니다.',
    accRemoteNeedKey: '먼저 라이선스를 입력하세요',
    accRemoteNeedUrl: '먼저 서버 주소를 입력하세요',
    accRemoteOnline: '온라인',
    accRemoteOffline: '오프라인',
    accRemoteTestOk: '연결 성공',
    accRemoteTestFailed: '연결 실패. 주소와 네트워크를 확인하세요.',
    accStreamingUnavailable: '스트리밍 사용 불가',
    accRemoteAutoSaved: '변경 사항은 자동 저장됩니다',
    accRemoteToggleHint: '이미 설정된 원격 ASR 세션을 강제로 종료하지 않으며, 번역은 기존 대체 규칙을 따릅니다.',
    accModelsTitle: '사용 가능한 모델',
    accModelsHint: '모델 선택은 각 기능 사용처(녹음 대화상자 / 번역 페이지 / 요약)에서 하세요.',
    accModelKindAsr: '음성 인식',
    accModelKindTranslate: '번역',
    accModelKindSummary: '요약',
    accModelKindTts: 'TTS',
    accModeStreaming: '스트리밍',
    accModeBatch: '파일',
    accSpeedTitle: '모델 속도 테스트',
    accSpeedRun: '속도 테스트',
    accSpeedRunAll: '전체 테스트',
    accSpeedTest: '테스트',
    accSpeedRunning: '테스트 중…',
    accSpeedColModel: '모델',
    accSpeedColLatency: '지연',
    accSpeedHint: '왕복 지연만 측정합니다(품질 평가 없음, 크레딧 차감 없음).',
    accBillingTitle: '크레딧 사용',
    accBillingHint: '크레딧은 게이트웨이에서「모델 단가 × 사용량」으로 청구됩니다: 음성 인식은 분당, LLM 토큰당, TTS 문자당.',
    accRedeemTitle: '코드 교환',
    accRedeemPlaceholder: '교환 코드 입력',
    accRedeemBtn: '교환',
    accRedeemSuccess: '+{added} 크레딧 충전됨',
    accRegisterBtn: '100 크레딧 받기',
    accRegisterSuccess: '등록 완료, 잔액 {credits} 크레딧',
    accLowBalance: '잔액 부족(남은 {credits}), 충전하세요',
    accLedgerTitle: '크레딧 내역',
    accLedgerEmpty: '기록 없음',
    accServerLabel: '서버: ',
    accServerDefaultBadge: '기본',
    accEditEndpoint: '서버 주소 편집',
    accEndpointEmptyHint: '비워 두고 저장하면 내장 기본 주소로 복원됩니다.',
    accConnected: '연결됨',
    accRetest: '다시 테스트',
    accRetry: '재시도',
    accClaimBtn: '100 크레딧 무료 받기',
    accClaimDesc: '새 기기를 등록하면 100 크레딧(90일간 유효)을 드립니다. 이 버전은 아직 다듬는 중입니다 — 문제를 발견하면 알려주세요. 채택된 문제에는 최소 20 크레딧을 더 드립니다.',
    accClaiming: '받는 중…',
    accClaimOk: '활성화됨 — {credits} 크레딧 지급',
    accClaimRestored: '계정이 복구되었습니다',
    accClaimSaveHint: '라이선스를 스크린샷하거나 복사해 보관하세요. 다른 컴퓨터에서 크레딧을 복구할 때 필요합니다.',
    accClaimLicenseLabel: '내 라이선스 (자동 입력되어 활성화됨)',
    accClaimFailed: '받기 실패: {error}',
    accClaimBalance: '현재 크레딧 잔액: {credits}',
    accClaimWebsiteHint: '공식 웹사이트 — 충전 카드를 구매해 크레딧을 충전할 수 있습니다:',
    accTaskTimeSpanHint: '시간 범위 = 이 작업의 첫 번째 ~ 마지막 과금 시각(로컬 시간). 음성 인식 요금은 녹음이 끝난 뒤 정산되므로 마지막 시각이 첫 시각보다 많이 늦을 수 있습니다.',
    accGiftNote: '증정 크레딧은 컴퓨터 기기당 한 번만 받을 수 있으며 90일간 유효합니다.',
    accWebsite: '공식 웹사이트',
    accWebsiteHint: '충전 카드를 구매해 크레딧을 충전하세요:',
    accWebsitePromo: '충전 카드 구매 · 크레딧 충전',
    accLicenseMigrationTitle: '컴퓨터를 바꾸시나요?',
    accLicenseMigrationRestore: '새 컴퓨터에서 기존 라이선스를 사용하면 원격 계정과 크레딧을 복구할 수 있습니다.',
    accLicenseMigrationSupport: '라이선스를 분실했거나 이전 지원이 필요하면 {email}로 문의하세요.',
    accLicenseMigrationLocal: '로컬 녹음, 기록, 모델 및 설정은 라이선스와 함께 이전되지 않습니다.',
  },
  ja: {
    accTitle: 'アカウント',
    accCredits: 'クレジット残高',
    accInfo: 'メッセージ',
    accFeedback: 'フィードバック',
    accFeedbackPlaceholder: '問題や提案を説明してください…',
    accScreenshotAttached: 'スクリーンショット添付済み',
    accScreenshotAttach: 'スクリーンショットを添付',
    accAttachLogs: 'ログファイルを添付…',
    accOpenLogFolder: 'ログフォルダを開く',
    accSupportHint: 'お困りごとはこちらまで',
    accSupportFeedbackHint: 'このページの「フィードバック」欄からもご報告いただけます。採用された場合、少なくとも 20 クレジットを追加進呈します。',
    accSupportCopied: '{email} をコピーしました — お気軽にメールください',
    accDiagAttach: '診断ログを添付（任意・メタデータのみ）',
    accDiagRange1: '前回の実行',
    accDiagRange2: '直近 2 回の実行',
    accDiagRange5: '直近 5 回の実行',
    accDiagRangeDay: '最近 24 時間',
    accDiagRangeRecording: '直近の録音セッション（ログ）',
    accContact: 'メールアドレス',
    accContactHint: 'メールアドレスをご記入ください —— ご返信できる唯一の方法です。採用された問題には少なくとも 20 クレジットを追加進呈します。',
    accSubmit: '送信',
    accLogHint: 'ログは既定では添付されません。チェックした場合のみ、選択した範囲の実行ログと手動で選んだログファイルを添付します。モデル・所要時間・長さ・エラー種別などのメタデータのみで、文字起こしや翻訳の本文は含まれません。送りたくない場合はチェックしないでください。',
    accFeedbackEmpty: 'フィードバック内容を入力してください',
    accFeedbackSent: 'フィードバックを送信しました。ありがとうございます！',
    accFeedbackFailed: '送信に失敗: {error}',
    accRefresh: '更新',
    accRefreshed: '更新しました',
    accRemoteTitle: 'リモートサービス',
    accRemoteUrl: 'サーバーアドレス',
    accRemoteKey: 'ライセンス(認証コード)',
    accRemoteEnable: 'リモートサービスを有効化',
    accRemoteTest: '接続テスト',
    accRemoteTesting: 'テスト中…',
    accRemoteSaved: '保存しました',
    accRemoteSaveFailed: '保存失敗: {error}',
    accRemoteErrLicenseConflict: '別のライセンス認証情報が保存されています。両方のコピーを保持し、クラウドサービスを一時停止しました。現在のアカウントのライセンスコードを保存し直し、古い平文コピーを確認してください。',
    accRemoteErrCredentialWriteFailed: 'ライセンス認証情報をシステムの認証情報ストアに書き込めませんでした。既存の認証情報/平文コピーは保持されているため、アカウントの切り替えは確認できません。',
    accRemoteErrCredentialReadbackFailed: '保存後にライセンス認証情報を読み戻せず、保存を確認できませんでした。既存の認証情報/平文コピーは保持されています。',
    accRemoteErrCredentialMigrationFailed: '古い平文のライセンス認証情報を安全に移行できませんでした。元の情報は保持されています。ライセンスコードを保存し直してください。',
    accRemoteErrCredentialReadFailed: '保存されたライセンス認証情報を読み取れませんでした。既存の認証情報/平文コピーは保持されているため、アカウントの切り替えは確認できません。',
    accRemoteErrRemoteConfigSaveFailed: 'リモートサービスの設定を保存できませんでした。もう一度お試しください。',
    accRemoteErrRegistrationSuperseded: '新しいリクエストまたはアカウント変更により、前の結果は破棄されました。現在のアカウントを確認してから再試行してください。',
    accRemoteErrRegistrationLicenseSaveFailed: 'ライセンスは発行されましたが、保存に失敗しました。ここで保存し直して、保存されたか確認してください。',
    accRemoteErrCredentialCleanupPending: '新しいライセンスは保存・読み戻し確認済みで、アカウントの切り替えも確認できました。古いローカルのライセンスファイルまたは競合マーカーの整理だけが保留中で、次回起動時に自動で再試行します。',
    accRemoteErrCredentialRollbackFailed: '以前のライセンスの自動復元を確認できませんでした。クラウドへのリクエストは一時停止され、既存の認証情報と競合マーカーは確認用に保持されています。認証情報の保存先を確認してから、現在のアカウントのライセンスを保存し直してください。',
    accRemoteErrUnknown: 'リモート設定の保存に失敗しました。リモートサービスカードで認証情報の状態を確認してから再試行してください。',
    accRemoteStorageConflictTitle: '認証情報の保存先が競合 — クラウドサービスを一時停止',
    accRemoteStorageConflictBody: '異なるライセンスのコピーが 2 つ見つかったため、両方を保持しています。解決するまでクラウドサービスは一時停止します。現在のアカウントのライセンスコードを保存し直し、古い平文コピーを確認してください。',
    accRemoteStorageFailureTitle: '保存されたライセンス認証情報を確認できません',
    accRemoteStorageFailureReadBody: '保存された認証情報を読み取れず、アカウントの切り替えが反映されたか確認できません。既存の認証情報/平文コピーは保持されています。',
    accRemoteStorageFailureSaveBody: '認証情報を保存または検証できず、アカウントの切り替えが反映されたか確認できません。既存の認証情報/平文コピーは保持されています。',
    accRemoteStorageFailureUnavailableBody: '認証情報の保存状態が利用できないため、どのアカウントが有効か確認できません。既存の認証情報/平文コピーは保持されています。',
    accRemoteStorageCleanupTitle: 'ライセンスは保存・確認済み — 古いファイルの整理待ち',
    accRemoteStorageCleanupBody: '新しいライセンスは保存され、読み戻しにも成功しました。アカウントの切り替えは確認済みです。古いローカルの平文ライセンスファイルまたは競合マーカーをまだ削除できていません。整理は次回起動時に自動で再試行されます。',
    accRemoteNeedKey: '先にライセンスを入力してください',
    accRemoteNeedUrl: '先にサーバーアドレスを入力してください',
    accRemoteOnline: 'オンライン',
    accRemoteOffline: 'オフライン',
    accRemoteTestOk: '接続成功',
    accRemoteTestFailed: '接続失敗。アドレスとネットワークを確認してください',
    accStreamingUnavailable: 'ストリーミング利用不可',
    accRemoteAutoSaved: '変更は自動保存されます',
    accRemoteToggleHint: '確立済みのリモート ASR セッションを強制終了せず、翻訳は既存のフォールバック規則に従います。',
    accModelsTitle: '利用可能なモデル',
    accModelsHint: 'モデル選択は各機能の使用場所(録音ダイアログ / 翻訳ページ / 要約)で行ってください。',
    accModelKindAsr: '音声認識',
    accModelKindTranslate: '翻訳',
    accModelKindSummary: '要約',
    accModelKindTts: 'TTS',
    accModeStreaming: 'ストリーミング',
    accModeBatch: 'ファイル',
    accSpeedTitle: 'モデル速度テスト',
    accSpeedRun: '速度テスト',
    accSpeedRunAll: '全モデルテスト',
    accSpeedTest: 'テスト',
    accSpeedRunning: 'テスト中…',
    accSpeedColModel: 'モデル',
    accSpeedColLatency: '遅延',
    accSpeedHint: '往復遅延のみ測定(品質評価なし、クレジット消費なし)。',
    accBillingTitle: 'クレジット使用',
    accBillingHint: 'クレジットはゲートウェイで「モデル単価 × 使用量」課金：音声認識は分単位、LLM はトークン単位、TTS は文字単位。',
    accRedeemTitle: 'チャージ / コード交換',
    accRedeemPlaceholder: '交換コードを入力',
    accRedeemBtn: '交換',
    accRedeemSuccess: '+{added} クレジットをチャージしました',
    accRegisterBtn: '100 クレジットを受け取る',
    accRegisterSuccess: '登録完了、残高 {credits} クレジット',
    accLowBalance: '残高不足(残り {credits})、チャージしてください',
    accLedgerTitle: 'クレジット履歴',
    accLedgerEmpty: '履歴なし',
    accServerLabel: 'サーバー：',
    accServerDefaultBadge: 'デフォルト',
    accEditEndpoint: 'サーバーアドレスを編集',
    accEndpointEmptyHint: '空欄のまま保存すると、組み込みのデフォルトアドレスに戻ります。',
    accConnected: '接続済み',
    accRetest: '再テスト',
    accRetry: '再試行',
    accClaimBtn: '100 クレジットを無料で受け取る',
    accClaimDesc: '新しい端末の登録で 100 クレジット進呈（90日間有効）。このバージョンはまだ調整中です —— 不具合を見つけたらぜひお知らせください。採用された問題にはさらに少なくとも 20 クレジット進呈します。',
    accClaiming: '受け取り中…',
    accClaimOk: '有効化しました — {credits} クレジットを付与',
    accClaimRestored: 'アカウントを復元しました',
    accClaimSaveHint: 'ライセンスをスクリーンショットまたはコピーして保存してください。別のパソコンでクレジットを復元する際に必要です。',
    accClaimLicenseLabel: 'あなたのライセンス（自動入力済み・有効）',
    accClaimFailed: '受け取り失敗: {error}',
    accClaimBalance: '現在のクレジット残高: {credits}',
    accClaimWebsiteHint: '公式サイト — チャージカードを購入してクレジットをチャージできます：',
    accTaskTimeSpanHint: '時間帯 = このタスクの最初〜最後の課金時刻（ローカル時間）。音声認識料金は録音終了後に精算されるため、最後の時刻は最初よりかなり遅くなることがあります。',
    accGiftNote: 'ギフトクレジットはパソコン1台につき1回のみ受け取れ、90日間有効です。',
    accWebsite: '公式サイト',
    accWebsiteHint: 'チャージカードの購入・クレジットのチャージ：',
    accWebsitePromo: 'チャージカード購入・クレジットチャージ',
    accLicenseMigrationTitle: 'パソコンを買い替えますか？',
    accLicenseMigrationRestore: '新しいパソコンで元のライセンスを使用すると、リモートアカウントとクレジットを復元できます。',
    accLicenseMigrationSupport: 'ライセンスを紛失した場合や移行サポートが必要な場合は、{email} までご連絡ください。',
    accLicenseMigrationLocal: 'ローカルの録音、履歴、モデル、設定はライセンスと一緒に移行されません。',
  },
}
