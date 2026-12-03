// src/lib/testAudioCorpus.ts
//
// 语音测试音频的语言与参考文本（2026-10-17 语言扩展）。
//
// 与 `frontend/src-tauri/example_audio_<code>.wav` 一一对应：
//   · zh / en / ja / ko / yue —— SenseVoice 官方 test_wavs（真人语音）
//   · 自建 Supertonic 3 合成（男女双声）
//   · 其余 —— Mozilla Common Voice 17（CC0）或 Google FLEURS（CC-BY-4.0）真人样本
//
// 参考文本 = 当前语料「应识别出的内容」，展示在测试弹窗里供用户对照
// （标点/简繁/数字形式允许有差异，UI 里另有小字说明）。

/** 有测试音频的语言（顺序 = 下拉排序）。 */
export const TEST_AUDIO_LANGS = [
  'zh',
  'en',
  'yue',
  'ja',
  'ko',
  'vi',
  'th',
  'id',
  'ms',
  'tl',
  'hi',
  'ar',
  'he',
  'fa',
  'fr',
  'de',
  'es',
  'pt',
  'it',
  'nl',
  'ca',
  'ru',
  'uk',
  'be',
  'pl',
  'cs',
  'sk',
  'hu',
  'ro',
  'bg',
  'hr',
  'sr',
  'sl',
  'mk',
  'bs',
  'sv',
  'da',
  'fi',
  'no',
  'is',
  'el',
  'tr',
  'lt',
  'lv',
  'et',
  'hy',
  'ka',
  'kk',
  'mn',
  'ne',
  'as',
  'bn',
  'gu',
  'kn',
  'mr',
  'pa',
  'ta',
  'te',
  'ur',
  'af',
  'ps',
] as const

export type TestAudioLang = (typeof TEST_AUDIO_LANGS)[number]

/** 参考文本。 */
export const TEST_AUDIO_CORPUS: Partial<Record<TestAudioLang, string>> = {
  'zh': "你好，我是安娜，欢迎使用语音识别测试。 今天的会议定在下午三点，地点是第三会议室。",
  'en': "The tribal chieftain called for the boy and presented him with 50 pieces of gold.",
  'yue': "呢幾個字都表達唔到我想講嘅意思。",
  'ja': "うちの中学は弁当制で、持って行けない場合は50円の学校販売のパンを買う。",
  'ko': "조금만 생각을 하면서 살면 훨씬 편할 거야.",
  'vi': "Nghiên cứu Trí tuệ nhân tạo bao gồm tạo ra những cỗ máy tự động hóa các tác vụ đòi hỏi hành vi thông minh.",
  'th': "การที่จะทำเค้กแต่งงานชั้นเลิศคุณจะต้องใช้น้ำตาลไอซิ่ง",
  'id': "Halo, saya Anna. Selamat datang di tes pengenalan suara. Rapat hari ini pukul tiga sore di ruang rapat tiga.",
  'ms': "Polis mengatakan bahawa mayat itu telah berada di sana selama satu hari.",
  'tl': "Katumbas ng kalahating oras ang pamamasyal sa makakatawag ng pansin na lugar.",
  'hi': "नमस्ते, मैं अन्ना हूँ। वाक् पहचान परीक्षण में आपका स्वागत है। आज की बैठक दोपहर तीन बजे तीसरे मीटिंग रूम में है।",
  'ar': "مرحبًا، أنا آنا. مرحبًا بك في اختبار التعرف على الكلام. اجتماع اليوم الساعة الثالثة بعد الظهر في غرفة الاجتماعات الثالثة.",
  'he': "הטנור שלנו שכח את קולו בביתו.",
  'fa': "از همه مهمتر، مهمترین همه",
  'fr': "Bonjour, je m'appelle Anna. Bienvenue au test de reconnaissance vocale. La réunion d'aujourd'hui est à trois heures de l'après-midi, dans la salle de réunion numéro trois.",
  'de': "Hallo, ich bin Anna. Willkommen zum Test der Spracherkennung. Das heutige Meeting ist um drei Uhr nachmittags im Besprechungsraum drei.",
  'es': "Hola, soy Ana. Bienvenida a la prueba de reconocimiento de voz. La reunión de hoy es a las tres de la tarde, en la sala de reuniones tres.",
  'pt': "Olá, sou a Anna. Bem-vindo ao teste de reconhecimento de voz. A reunião de hoje é às três da tarde, na sala de reuniões número três.",
  'it': "Ciao, sono Anna. Benvenuto al test di riconoscimento vocale. La riunione di oggi è alle tre del pomeriggio, nella sala riunioni numero tre.",
  'nl': "Hallo, ik ben Anna. Welkom bij de spraakherkenningstest. De vergadering van vandaag is om drie uur 's middags in vergaderruimte drie.",
  'ca': "Boca sense queixals, molí sense mola.",
  'ru': "Здравствуйте, меня зовут Анна. Добро пожаловать на тест распознавания речи. Сегодняшняя встреча состоится в три часа дня, в зале номер три.",
  'uk': "Вітаю, мене звати Анна. Ласкаво просимо до тесту розпізнавання мовлення. Сьогоднішня зустріч відбудеться о третій годині дня в третій переговорній кімнаті.",
  'be': "І на гэтым кірунку нас чакаюць вялікія складанасці.",
  'pl': "Dzień dobry, jestem Anna. Witamy w teście rozpoznawania mowy. Dzisiejsze spotkanie jest o trzeciej po południu w trzeciej sali konferencyjnej.",
  'cs': "Dobrý den, jsem Anna. Vítejte v testu rozpoznávání řeči. Dnešní schůzka je ve tři odpoledne ve třetí zasedací místnosti.",
  'sk': "Dobrý deň, som Anna. Vitajte v teste rozpoznávania reči. Dnešné stretnutie je o tretej popoludní v tretej zasadačke.",
  'hu': "Helló, Anna vagyok. Üdvözlöm a beszédfelismerési tesztben. A mai megbeszélés délután háromkor lesz a harmadik tárgyalóban.",
  'ro': "Bună, sunt Anna. Bine ați venit la testul de recunoaștere vocală. Ședința de astăzi este la ora trei după-amiaza în sala de ședințe trei.",
  'bg': "Здравейте, аз съм Анна. Добре дошли в теста за разпознаване на реч. Днешната среща е в три следобед в третата заседателна зала.",
  'hr': "Bok, ja sam Anna. Dobro došli na test prepoznavanja govora. Današnji sastanak je u tri sata poslije podneva u trećoj sobi za sastanke.",
  'sr': "И понесе шест товара блага;",
  'sl': "Pozdravljeni, jaz sem Anna. Dobrodošli v testu prepoznavanja govora. Današnji sestanek je ob treh popoldne v tretji sejni sobi.",
  'mk': "Старецот се фати за главата.",
  'bs': "Rezultat analize zapleta će bit objavljen na javnoj web stranici.",
  'sv': "Hej, jag heter Anna. Välkommen till testet för taligenkänning. Dagens möte är klockan tre på eftermiddagen i mötesrum tre.",
  'da': "Hej, jeg er Anna. Velkommen til testen af talegenkendelse. Dagens møde er klokken tre om eftermiddagen i mødelokale tre.",
  'fi': "Hei, olen Anna. Tervetuloa puheentunnistuksen testiin. Tämän päivän kokous on kello kolme iltapäivällä kolmannessa kokoushuoneessa.",
  'no': "Grunnet Aucklands 2 havner er det flere strender. De mest populære er på 3 steder.",
  'is': "Almenningsgarðurinn nær yfir 19.500 km² og skiptist í 14 mismunandi vistkerfi sem styðja mismunandi dýralíf.",
  'el': "Γεια σας, είμαι η Άννα. Καλώς ήρθατε στη δοκιμή αναγνώρισης ομιλίας. Η σημερινή συνάντηση είναι στις τρεις το απόγευμα στην τρίτη αίθουσα συνεδριάσεων.",
  'tr': "Merhaba, ben Anna. Konuşma tanıma testine hoş geldiniz. Bugünkü toplantı öğleden sonra saat üçte üçüncü toplantı odasında.",
  'lt': "Sveiki, aš esu Ana. Sveiki atvykę į kalbos atpažinimo testą. Šiandieninis susitikimas yra trečią valandą po pietų trečiajame posėdžių kambaryje.",
  'lv': "Sveiki, esmu Anna. Laipni lūdzam runas atpazīšanas testā. Šodienas sanāksme ir pulksten trijos pēcpusdienā trešajā sanāksmju telpā.",
  'et': "Tere, mina olen Anna. Tere tulemast kõnetuvastuse testi. Tänane koosolek on kell kolm pärastlõunal kolmandas koosolekuruumis.",
  'hy': "Միջպետական հարաբերություններում կարևոր դեր էին խաղում քաղաքական ամուսնությունները։",
  'ka': "სორბონის თეოლოგიის ფაკულტეტმა ბერძნულის სწავლა აკრძალა და რაბლეს ჯგუფი დაიშალა.",
  'kk': "Әйел күйеуін сыйлауды білмесе де, қызғануды біледі.",
  'mn': "Эрчүүдийн ганцаардлыг эмэгтэйчүүд ойлгох нь ховор юм.",
  'ne': "यहाँहरुको दिन सुखद अनि फलदायी होस् ।",
  'as': "আমাৰ ঘৰত তলা মৰা অৱস্থাত ওছৰৰে ঘৰত মানুহ নথকা সময়ত চুৰি হৈছিল।",
  'bn': "তবে কয়েক মাস পর তিনি অবসর নেন।",
  'gu': "મૂળભૂત વસ્તી સહેજ પણ બદલાઈ નથી, તેમને હજુ પણ પહેલાં જેવી જ અનુરૂપતાની જરૂર છે.",
  'kn': "ಈ ಸೀಸನ್‌ನಲ್ಲಿನ ರೋಗದ ಮೊದಲ ಪ್ರಕರಣವು ಜುಲೈ ಕೊನೆಯಲ್ಲಿ ವರದಿಯಾಯಿತು.",
  'mr': "गोविंदपंत व मीराबाई हे त्यांचे आजोबा आजी होत.",
  'pa': "ਬਾਬੇ ਦੀ ਸ਼ੋਹਰਤ ਸਾਰੀ ਦੁਨੀਆ ਵਿੱਚ ਫੈਲ ਗਈ",
  'ta': "கிரேக்கர்கள் இந்த மாதிரியான வீண் கனவு காண்பதில் பெரிய ஆட்கள்தான்.",
  'te': "బద్దకంపు మొద్దు బల్లపై నెక్కెరా",
  'ur': "اس کا مخمصہ یہ ہے کہ عوامی تائید نوازشریف کے ساتھ ہے۔",
  'af': "Dit is dus belangrik dat jou akademiese gedrag altyd eties is.",
  'ps': "خبري ښې کوې ، لکۍ يې کږۍ کوې.",
}

/** 参考文本（没有语料时返回 null）。 */
export function testAudioReference(code: string): string | null {
  const text = TEST_AUDIO_CORPUS[code as TestAudioLang]
  return text && text.trim() ? text : null
}

/**
 * 在「模型支持 ∩ 有音频」里挑测试语言：
 * 优先界面语言（zh-Hant → zh），其次英语，再其次列表第一个。
 */
export function pickTestLanguage(supported: string[], uiLanguage: string): string {
  const pool = supported.filter((c) => (TEST_AUDIO_LANGS as readonly string[]).includes(c))
  if (pool.length === 0) return 'en'
  const wanted = uiLanguage === 'zh-Hant' ? 'zh' : uiLanguage
  if (pool.includes(wanted)) return wanted
  if (pool.includes('en')) return 'en'
  return pool[0]
}
