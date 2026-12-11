# lookmovie-dl

أداة سطر أوامر مكتوبة بـ **Rust** لتحميل الأفلام والمسلسلات من موقع
[lookmovie2.to](https://www.lookmovie2.to) — بتشتغل بنفس طريقة المشغّل
(player) بتاع الموقع بالظبط، من غير متصفح.

## إزاي الموقع بيشتغل (من جوه)

فحصنا كود المشغّل بتاع الموقع (`player.js`) ولقينا التسلسل ده:

1. صفحة التشغيل فيها بيانات مضمّنة: `window.show_storage` (للمسلسلات)
   أو `window.movie_storage` (للأفلام) جواها `hash` و`expires` وقايمة
   الحلقات بـ `id_episode` لكل حلقة.
2. المشغّل بينده:
   `GET /api/v1/security/episode-access?id_episode=<id>&hash=<hash>&expires=<expires>`
   (أو `movie-access?id_movie=<id>` للأفلام) وهيدر `X-Requested-With: XMLHttpRequest`.
3. الـ API بيرجع روابط `streams` لكل جودة (‏360/480/720/1080) — كل رابط
   **[playlist‏](https://en.wikipedia.org/wiki/HTTP_Live_Streaming)‏ HLS (.m3u8)**
   فيه segments من نوع MPEG-TS، وقايمة تراجم (فيها عربي).
4. الأداة بتنزّل الـ segments بالتوازي وتلزقها في ملف واحد.

> للضيوف الـ API بيرجع 720p و1080p بقيمة `null` (دول Premium)،
> فالأداة بتنزّل أعلى جودة متاحة (عادة 480p) وبتنبّهك لو طلبت جودة مقفولة.

## البناء والتشغيل

محتاج Rust (أي إصدار حديث) — الـ dependencies بتتظبط تلقائياً بـ Cargo:

```powershell
cargo build --release
```

الملف التنفيذي هيبقى في `target\release\lookmovie-dl.exe` (على Windows)
أو `target/release/lookmovie-dl` (Linux/macOS).

### أمثلة

```powershell
# تحميل الحلقة اللي في الرابط ده (الموسم الرابع، الحلقة السادسة)
.\target\release\lookmovie-dl.exe "https://www.lookmovie2.to/shows/play/1692288255-lupin-2021#S4-E6-466173"

# عرض مواسم وحلقات المسلسل من غير تحميل
.\target\release\lookmovie-dl.exe "https://www.lookmovie2.to/shows/play/1692288255-lupin-2021" --list

# عرض جودات وتراجم حلقة معينة
.\target\release\lookmovie-dl.exe "https://www.lookmovie2.to/shows/play/1692288255-lupin-2021" --season 3 --episode 2 --list

# اختيار حلقة بالموسم/الحلقة بدل الـ fragment
.\target\release\lookmovie-dl.exe "https://www.lookmovie2.to/shows/play/1692288255-lupin-2021" --season 1 --episode 1

# جودة معينة + مكان حفظ + من غير ترجمة
.\target\release\lookmovie-dl.exe "<page-url>" --quality 480 --output-dir downloads --subtitle-lang none

# فيلم
.\target\release\lookmovie-dl.exe "<movie-page-url>"

# رابط m3u8 مباشر (من أي مصدر HLS)
.\target\release\lookmovie-dl.exe "<direct-m3u8-url>"
```

يقبل كمان الـ slug بس (من غير الدومين):
`lookmovie-dl 1692288255-lupin-2021 --season 4 --episode 6`

## الواجهة الرسومية (GUI)

شغّل البرنامج من غير أي وسيط وسيفتح واجهة رسومية (egui):

```powershell
.\target\release\lookmovie-dl.exe            # أو
.\target\release\lookmovie-dl.exe --gui "<page-url>"
```

في الواجهة: الصق الرابط واضغط **Load**، اختر الموسم والحلقة والجودة ولغة
الترجمة ومجلد الخرج (فيه زر Browse)، اختر طريقة التحويل لــ MP4، واضغط
**Download**. التقدم بيظهر في شريط + سجل أحداث، والتحميل في الخلفية
فالواجهة ما بتتجمدش. بناء من غير واجهة (CLI بس) ممكن بـ
`cargo build --release --no-default-features`.

## الاختيارات (options)

| الاختيار | الوصف | الافتراضي |
|---|---|---|
| `--season` / `--episode` | اختيار الحلقة بدل الـ `#S4-E6-466173` اللي في الرابط | — |
| `--quality` | `360` / `480` / `720` / `1080` / `highest` | أعلى متاح |
| `--output` | مسار ملف الخرج (بامتداد) أو مجلد | اسم تلقائي |
| `--output-dir` | مجلد حفظ الملف باسم تلقائي | المجلد الحالي |
| `--subtitle-lang` | لغة الترجمة: `ar` (عربي)، `en`، `fr`... أو `none` | `ar` |
| `--concurrency` | عدد الـ segments اللي بتنزل بالتوازي | `8` |
| `--retries` | محاولات إعادة المحاولة لكل segment | `5` |
| `--timeout` | ثواني من غير أي بيانات قبل اعتبار الطلب واقف | `180` |
| `--mux <auto\|native\|ffmpeg\|never>` | تحويل TS لــ MP4:‏ `native` = الـ muxer المدمج (من غير ffmpeg)، `auto` = مدمج وبعده ffmpeg احتياطياً، `ffmpeg` = ffmpeg بس (`always` alias قديم)، `never` = ‏`.ts` بس | `auto` |
| `--ffmpeg <path>` | مسار صريح لملف ffmpeg | بحث في PATH |
| `--keep-segments` | الاحتفاظ بملفات الـ segments المؤقتة | لا |
| `--list` | عرض الحلقات/الجودات بس، من غير تحميل | لا |
| `--max-segments` | تنزيل أول N segments بس (تجربة) | الكل |

## صيغة الخرج والتحويل لـ MP4 من غير ffmpeg

الافتراضي (`--mux auto`) بيستخدم **MP4 muxer مكتوب بـ Rust جوّه الأداة
نفسها** (`src/mp4mux.rs`) — مش محتاج أي أدوات خارجية:

1. بيقرا حزم الـ MPEG-TS ويفك الـ PAT/PMT للوصول لتراكات الصوت والصورة
2. بيجمّع حزم PES، وبيحوّل NALs الـ H.264 من Annex-B لعينات (samples)
   بأطوال مسبقة، وبينقل SPS/PPS لصندوق `avcC` (مع تحليل أبعاد الصورة من الـ SPS)
3. بيحوّل فريمات AAC (ADTS) لعينات AAC خام مع واصف `esds`
4. بيبني صناديق MP4 القياسية (`ftyp/moov/mdat` بأسلوب faststart) مع
   `stts/stss/ctts/stsc/stsz/stco` — الـ `ctts` بيعالج ترتيب الـ B-frames

ده تحويل حاويات (remux) مش إعادة ترميز: نفس بيانات الصوت والصورة
بالظبط، فالجودة ما بتتأثرش والسرعة عالية. المدعوم حالياً H.264 + AAC
(وهو اللي الموقع بيقدّمه)؛ لو الكوديك غير مدعوم بتقع الأداة لاستخدام
ffmpeg لو موجود، وإلا بتسيب الخرج `.ts`.

لو اخترت `--mux ffmpeg` بيتم التحويل بـ ffmpeg كالمعتاد (وبيدمج الترجمة
جوه الـ MP4). مع الـ muxer المدمج الترجمة بتفضل ملف خارجي جنب الفيديو.

- **الترجمة**: بتتحفظ جنب الفيديو بنفس الاسم وامتداد `.ar.vtt` مثلاً.
- اسم الملف التلقائي للمسلسلات: `Lupin S04E06 [480p].ts` (أو `.mp4` بعد التحويل)
  وللأفلام: `Movie Title (2024) [480p].ts`

## الاستكمال (Resume) والبطء

- الـ segments بتنزل في مجلد `<اسم-الملف>.parts` جنب الخرج — لو التحميل
  وقف لأي سبب، إعادة تشغيل نفس الأمر بيكمل من اللي نزل بس (بيتحقق من
  كل segment عن طريق الـ TS sync byte‏ `0x47`).
- سيرفرات الـ CDN بتاعة الموقع أحياناً بتاخد وقت طويل في توليد أول طلب
  لكل segment (ممكن دقائق)، وبعدين بترد بسرعة من الكاش. عشان كده
  الـ `--timeout` محسوب على **غياب البيانات** مش على زمن الطلب الكلي،
  وفيه retries تلقائية. لو حلقة بطيئة، زوّد `--concurrency 16`.

## هيكل المشروع

```
src/
  main.rs       واجهة CLI (ومن غير URL بيفتح الـ GUI)
  gui.rs        الواجهة الرسومية (egui) — اختيار الحلقة/الجودة/الترجمة وتقدم مباشر
  core.rs       محرك التحميل المشترك بين CLI والواجهة (أحداث logs/progress)
  site.rs       تحليل صفحة التشغيل + نداء episode-access / movie-access
  hls.rs        تحليل قوائم m3u8 ‏(master/media، AES-128، EXT-X-MAP/BYTERANGE)
  downloader.rs تنزيل متوازي + retries + resume + لصق الـ segments
  mp4mux.rs     محوّل TS لــ MP4 أصلي بـ Rust (من غير ffmpeg)
  mux.rs        تحويل TS لــ MP4 بـ ffmpeg (احتياطي اختياري)
```

## ملاحظة

الأداة معمولة للاستخدام الشخصي مع المحتوى اللي ليك حق تنزّله. احترام
حقوق النشر وشروط خدمة الموقع مسؤولية المستخدم.
