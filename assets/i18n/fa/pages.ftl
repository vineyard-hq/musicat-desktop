members-title = اعضا
members-empty = برای دیدن افرادی که با شما گوش می‌دهند، یک نشست را شروع کنید یا به آن بپیوندید
members-picked = آهنگ در حال پخش در صف قرار گرفت

# login
login-restoring = در حال بررسی جلسه ذخیره‌شده شما…
login-authorizing = در انتظار تأیید در مرورگر شما…
login-browser-confirmed = برای تکمیل ورود به Musicat برگردید.
login-signed-in = وارد شده به‌عنوان { $name }
login-failed-title = ورود ناموفق بود
login-window-title = ورود به { $provider }
login-problem-region = این سرویس در منطقهٔ شما در دسترس نیست.
login-problem-credentials = جلسه ذخیره‌شده شما برای این سرویس دیگر معتبر نیست. برای ادامه دوباره وارد شوید.
login-problem-password = رمز عبور اشتباه است
login-problem-network = Musicat نتوانست به سرویس موسیقی دسترسی پیدا کند. اتصال اینترنت خود را بررسی کنید و دوباره تلاش کنید.
login-problem-blocked = سرویس موسیقی از شبکهٔ شما اتصال نمی‌پذیرد. اگر VPN استفاده می‌کنید، سرور دیگری را امتحان کنید یا آن را خاموش کنید.
login-problem-cancelled = ورود در مرورگر تأیید نشد یا زمان آن تمام شد. برای تکمیل دوباره شروع کنید.
login-problem-refused = سرویس ورود را رد کرد. کمی صبر کنید و دوباره تلاش کنید.
login-problem-premium = این سرویس برای پخش به حساب پولی نیاز دارد.
login-problem-subscription = اشتراک در دسترس نیست.
login-sign-in = ورود با { $provider }
login-connect-cookies = چسباندن دستی کوکی‌ها
login-cookie-open = باز کردن { $provider }
login-cookie-submit = ادامه
login-cookie-hint = سربرگ درخواست Cookie را اینجا بچسبانید
login-cookie-step-1 = music.youtube.com را باز کنید و مطمئن شوید وارد شده‌اید. پنجره ناشناس بهترین گزینه است.
login-cookie-step-2 = F12 را بزنید، زبانه Network را باز کنید و صفحه را دوباره بارگذاری کنید.
login-cookie-step-3 = هر درخواستی با نام «browse» یا «next» را انتخاب کنید.
login-cookie-step-4 = در بخش Headers، Cookie را زیر Request Headers پیدا کنید، روی آن راست‌کلیک کنید و مقدارش را کپی کنید.
login-cookie-step-note = حتماً کل مقدار را بچسبانید، از جمله SAPISID و ‎__Secure-3PAPISID.
login-cookie-header-title = کوکی‌های { $provider } خود را بچسبانید تا ورود کامل شود
login-guest-title = حالت مهمان
login-guest-use = استفاده از حالت مهمان
login-device-code = این کد را در { $url } وارد کنید
login-quick-connect = ورود با Quick Connect
login-username-hint = نام کاربری
login-password-hint = رمز عبور
login-account-title = انتخاب حساب
login-account-detail = این جلسه به بیش از یک حساب Google وارد شده است. حسابی را که Musicat باید استفاده کند انتخاب کنید.
login-profile-title = انتخاب پروفایل
login-profile-detail = این حساب بیش از یک پروفایل دارد. پروفایلی را که Musicat باید استفاده کند انتخاب کنید.
login-server-pick-title = یک سرور انتخاب کنید
login-server-pick-detail = یک سرور برای این حساب انتخاب کنید.
login-library-title = یک کتابخانهٔ موسیقی انتخاب کنید
login-library-detail = این سرور بیش از یک کتابخانهٔ موسیقی دارد. کتابخانه‌ای را که Musicat باید نشان دهد انتخاب کنید.
login-choose-title = ورود به { $provider }
login-choose-detail = نحوه ورود به { $provider } را انتخاب کنید.
login-providers = سرویس‌های موسیقی
login-welcome-title = به Musicat خوش آمدید
login-welcome-detail = می‌توانید بعداً در تنظیمات سرویس‌های بیشتری اضافه کنید.
login-or = یا
login-offline-title = آفلاین
login-offline-use = ادامه به‌صورت آفلاین
folder-empty = این پوشه خالی است
folder-missing = این پوشه دیگر در کتابخانهٔ شما نیست

# album and playlist pages

# artist page
artist-eyebrow = هنرمند
artist-monthly-listeners =
    { $count ->
        [one] { $value } شنونده ماهانه
       *[other] { $value } شنونده ماهانه
    }
artist-followers = { $count ->
    [one] { $value } دنبال‌کننده
   *[other] { $value } دنبال‌کننده
}
artist-popular = محبوب‌ترین‌ها
artist-popular-empty = هنوز چیزی از این هنرمند برای پخش نیست
artist-favorite-songs = آهنگ‌های محبوب شما
artist-favorite-songs-count =
    { $count ->
        [one] { $count } آهنگ در علاقه‌مندی‌های شما
       *[other] { $count } آهنگ در علاقه‌مندی‌های شما
    }
artist-releases = انتشارها
release-countdown-heading = شمارش معکوس انتشار
release-countdown-left =
    در { $days ->
        [one] { $days } روز
       *[other] { $days } روز
    }، { $hours ->
        [one] { $hours } ساعت
       *[other] { $hours } ساعت
    }، { $minutes ->
        [one] { $minutes } دقیقه
       *[other] { $minutes } دقیقه
    } و { $seconds ->
        [one] { $seconds } ثانیه
       *[other] { $seconds } ثانیه
    } منتشر می‌شود
release-countdown-days = { $count ->
        [one] روز
       *[other] روز
    }
release-countdown-hours = { $count ->
        [one] ساعت
       *[other] ساعت
    }
release-countdown-minutes = { $count ->
        [one] دقیقه
       *[other] دقیقه
    }
release-countdown-seconds = { $count ->
        [one] ثانیه
       *[other] ثانیه
    }
artist-filter-all = همه
artist-filter-singles = تک‌آهنگ‌ها
artist-filter-eps = ئی‌پی‌ها
artist-appears-on = حضور در
artist-playlists = لیست‌های پخش
album-also-like = شاید این‌ها را هم بپسندید
album-more-by = بیشتر از ⁨{ $artist }⁩
album-similar-artists = هنرمندان مشابه
album-label = ℗ ⁨{ $label }⁩
album-disc = دیسک { $number }
album-disc-work = دیسک { $number } · { $work }
album-other-tracks = آهنگ‌های دیگر

# user profile page
user-eyebrow = پروفایل
user-followers = { $count ->
    [one] { $value } دنبال‌کننده
   *[other] { $value } دنبال‌کننده
}
user-following = { $count ->
   *[other] { $value } دنبال‌شونده
}
user-playlists = لیست‌های پخش عمومی
user-playlists-empty = هنوز لیست پخش عمومی وجود ندارد

# home page
home-quick-picks = انتخاب‌های سریع
home-quick-picks-empty = چند آهنگ را پسند کنید تا اینجا نمایش داده شوند
home-recently-added = اخیراً اضافه‌شده
home-newest-releases = تازه‌ترین انتشارها
home-recently-played = اخیراً پخش‌شده
home-most-played = بیشترین پخش شده
home-favorite-albums = آلبوم‌های محبوب
home-artists = هنرمندان
home-collection-albums = آلبوم‌های مجموعه شما

# powerbar (quick search)
powerbar-title = جست‌وجوی سریع
powerbar-open = باز کردن
powerbar-queue = صف پخش
powerbar-song = رفتن به آهنگ

# search page
search-placeholder = چه می‌خواهید گوش دهید؟
search-browse = مرور
search-submit = جست‌وجو
search-open-link = باز کردن پیوند در Musicat
search-recent = جست‌وجوهای اخیر
search-forget = حذف از تاریخچه
genre-empty = هنوز چیزی اینجا نیست
genre-featured = ویژه
search-best-match = بهترین نتیجه
search-no-matches = نتیجه‌ای نیست
search-results = نتایج
search-artists = هنرمندان
search-albums-playlists = آلبوم‌ها و لیست‌های پخش
search-tag = { $kind } ·
search-saved =
    { $count ->
        [one] { $count } آهنگ در کتابخانه
       *[other] { $count } آهنگ در کتابخانه
    }

# song page
song-eyebrow = آهنگ
song-view-album = مشاهده آلبوم
song-on-album = در آلبوم ⁨{ $album }⁩
song-similar = آهنگ‌های مشابه
song-yours = مال شما
song-yours-plays = { $count ->
    [one] { $count } بار پخشش کرده‌اید
   *[other] { $count } بار پخشش کرده‌اید
}
song-yours-liked = در { $date } پسندیده‌اید
song-yours-playlists = { $count ->
    [one] در لیست پخش شما
   *[other] در لیست‌های پخش شما
}
song-show-in-folder = نمایش در پوشه
song-album-artist = هنرمند آلبوم
song-streams-count = { $count ->
    [one] { $shown } پخش
   *[other] { $shown } پخش
}
song-position = جایگاه
song-label = ناشر
song-disc-track = دیسک { $disc }، قطعه { $track }
song-track = قطعه { $track }
song-credits = عوامل
song-description = توضیحات
song-fan-plays = { $count ->
    [one] { $shown } پخش
   *[other] { $shown } پخش
}
song-performed-by = اجرا توسط
song-credits-performance = اجرا‌کنندگان
song-credits-writing = آهنگسازی و متن ترانه
song-credits-production = تهیه‌کنندگی و مهندسی صدا
song-credits-sources = منابع
song-role-main-artist = هنرمند اصلی
song-role-featured-artist = هنرمند مهمان
song-role-performer = اجرا‌کننده
song-role-remixer = ریمیکس‌کننده
song-role-actor = بازیگر
song-role-conductor = رهبر ارکستر
song-role-orchestra = ارکستر
song-role-composer = آهنگساز
song-role-lyricist = ترانه‌سرا
song-role-writer = نویسنده
song-role-arranger = تنظیم‌کننده
song-role-producer = تهیه‌کننده
song-role-co-producer = تهیه‌کنندهٔ مشترک
song-role-mixing-engineer = مهندس میکس
song-role-mastering-engineer = مهندس مسترینگ
song-role-recording-engineer = مهندس ضبط
song-role-engineer = مهندس
song-role-publisher = ناشر
song-role-assistant-engineer = دستیار مهندس
song-role-executive-producer = تهیه‌کنندهٔ اجرایی
song-role-vocalist = آواز
song-role-background-vocalist = آواز پس‌زمینه
song-role-programmer = برنامه‌نویسی
song-role-soloist = تک‌نواز
song-role-choir = گروه کر
song-role-chorus-master = رهبر گروه کر
song-role-concertmaster = کنسرت‌مایستر
song-tempo = تمپو
song-language = زبان
song-explicit = صریح
song-local = فایل محلی
artist-about = درباره هنرمند
artist-about-fallback = آهنگ‌های محبوب و آثار این هنرمند را بشناسید.
artist-about-open = رفتن به هنرمند
song-copyright = © { $notice }
track-row-name = { $title } از { $artists }

# tags
tags-edit-title = ویرایش برچسب‌ها
tags-sheet-song = آهنگ
tags-sheet-album = آلبوم
tags-sheet-details = جزئیات
tags-title = عنوان
tags-artist = هنرمند
tags-artists = هنرمندان
tags-add-artist = افزودن هنرمند
tags-remove-artist = حذف این هنرمند
tags-track = شماره قطعه
tags-track-total = تعداد قطعه‌های انتشار
tags-disc = شماره دیسک
tags-disc-total = تعداد دیسک‌های انتشار
tags-album = آلبوم
tags-album-artist = هنرمند آلبوم
tags-album-artists = هنرمندان آلبوم
tags-year = سال
tags-genre = ژانر
tags-composer = آهنگساز
tags-publisher = ناشر
tags-isrc = ISRC
tags-comment = نظر
tags-keep-dates = حفظ تاریخ فایل

# New releases
releases-eyebrow = از هنرمندانی که دنبال می‌کنید
releases-checking = در حال بررسی { $done } از { $total } هنرمند
releases-filters = نوع انتشار
releases-filter-albums = آلبوم‌ها
releases-filter-singles = تک‌آهنگ‌ها و ئی‌پی‌ها
releases-filter-compilations = مجموعه‌ها
releases-filter-appears-on = حضور در
releases-empty = در این بازه انتشاری از هنرمندانی که دنبال می‌کنید نیست.
releases-no-artists = هنرمندان را دنبال کنید تا انتشارهای تازه‌شان را اینجا ببینید.
releases-filtered = انتشاری از این نوع‌ها نیست.
releases-not-loaded = انتشارهای تازه بارگذاری نشدند.
releases-load-more = بارگذاری بیشتر
releases-this-week = این هفته
releases-last-week = هفتهٔ گذشته
releases-month = { $month ->
    [1] ژانویه
    [2] فوریه
    [3] مارس
    [4] آوریل
    [5] مه
    [6] ژوئن
    [7] ژوئیه
    [8] اوت
    [9] سپتامبر
    [10] اکتبر
    [11] نوامبر
   *[12] دسامبر
}
releases-month-year = { releases-month } { $year }
releases-unsupported = این سرویس هنوز از انتشارهای تازه پشتیبانی نمی‌کند.
releases-guest = انتشارهای تازه در حالت مهمان در دسترس نیست. بدون ورود به حساب، Musicat نمی‌داند کدام هنرمندان را دنبال می‌کنید.
releases-offline = برای کامل شدن بارگذاری انتشارهای تازه، دوباره وصل شوید.
releases-incomplete = انتشارهای بعضی هنرمندان بارگذاری نشد.
