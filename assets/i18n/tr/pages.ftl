members-title = Üyeler
members-empty = Seninle birlikte kimlerin dinlediğini görmek için bir oturum başlat ya da bir oturuma katıl
members-picked = Şu an çalan şarkıyı sıraya ekledi

# login
login-restoring = Kayıtlı oturumun denetleniyor…
login-authorizing = Tarayıcında izin verilmesi bekleniyor…
login-browser-confirmed = Oturum açmayı tamamlamak için Musicat'a dön.
login-signed-in = { $name } olarak oturum açıldı
login-failed-title = Oturum açılamadı
login-window-title = { $provider } oturumu aç
login-problem-region = Hizmet bölgende kullanılamıyor.
login-problem-credentials = Bu servis için kayıtlı oturumun artık geçerli değil. Sürdürmek için yeniden oturum aç.
login-problem-password = Sunucu bu kullanıcı adını ve parolayı kabul etmedi. Bilgilerini denetleyip yeniden dene.
login-problem-network = Musicat, müzik hizmetine ulaşamadı. İnternet bağlantını denetleyip yeniden dene.
login-problem-blocked = Müzik servisi, ağından gelen bağlantıları reddediyor. VPN kullanıyorsan başka bir sunucu dene ya da VPN'i kapat.
login-problem-cancelled = Oturum açma tarayıcıda onaylanmadı ya da süresi doldu. Bitirmek için yeniden başla.
login-problem-refused = Hizmet oturum açma isteğini geri çevirdi. Biraz bekleyip yeniden dene.
login-problem-premium = Bu hizmette çalmak için ücretli bir hesap gerekiyor.
login-problem-subscription = Abonelik kullanılamıyor.
login-sign-in = { $provider } ile oturum aç
login-connect-cookies = Çerezleri elle yapıştır
login-cookie-open = { $provider } sitesini aç
login-cookie-submit = Sürdür
login-cookie-hint = Cookie istek başlığını buraya yapıştır
login-cookie-step-1 = music.youtube.com adresini aç ve oturumunun açık olduğundan emin ol. En iyi sonucu gizli pencerede alırsın.
login-cookie-step-2 = F12'ye bas, Network sekmesini aç ve sayfayı yeniden yükle.
login-cookie-step-3 = "browse" ya da "next" adlı herhangi bir isteği seç.
login-cookie-step-4 = Headers içinde Request Headers altındaki Cookie'yi bul, sağ tıklayıp değerini kopyala.
login-cookie-step-note = SAPISID ve __Secure-3PAPISID dahil olmak üzere değerin tamamını yapıştırdığından emin ol.
login-cookie-header-title = Oturum açmayı bitirmek için { $provider } çerezlerini yapıştır
login-guest-title = Konuk modu
login-guest-use = Konuk modunu kullan
login-device-code = Bu kodu { $url } adresinde gir
login-quick-connect = Quick Connect ile oturum aç
login-username-hint = Kullanıcı adı
login-password-hint = Parola
login-account-title = Bir hesap seç
login-account-detail = Bu oturumda birden çok Google hesabı açık. Musicat'ın kullanacağı hesabı seç.
login-profile-title = Profil seç
login-profile-detail = Bu hesapta birden fazla profil var. Musicat'ın kullanacağı profili seç.
login-server-pick-title = Bir sunucu seç
login-server-pick-detail = Bu hesap için bir sunucu seç.
login-library-title = Bir müzik kitaplığı seç
login-library-detail = Bu sunucuda birden fazla müzik kitaplığı var. Musicat'ın göstereceği kitaplığı seç.
login-choose-title = { $provider } oturumu aç
login-choose-detail = { $provider } için oturum açma yolunu seç.
login-providers = Müzik servisleri
login-welcome-title = Musicat'a hoş geldin
login-welcome-detail = Daha sonra Ayarlar'dan başka servisler ekleyebilirsin.
login-or = veya
login-offline-title = Çevrimdışı
login-offline-use = Çevrimdışı sürdür
folder-empty = Bu klasör boş
folder-missing = Bu klasör artık kitaplığında değil

# album and playlist pages

# artist page
artist-eyebrow = Sanatçı
artist-monthly-listeners =
    { $count ->
       *[other] { $value } aylık dinleyici
    }
artist-followers = { $count ->
    [one] { $value } takipçi
   *[other] { $value } takipçi
}
artist-popular = Popüler
artist-popular-empty = Bu sanatçıdan çalınacak bir şey henüz yok
artist-favorite-songs = Favori şarkıların
artist-favorite-songs-count = { $count ->
    [one] Favorilerinde { $count } şarkı
   *[other] Favorilerinde { $count } şarkı
}
artist-releases = Yayınlar
release-countdown-heading = Yayına kalan süre
release-countdown-left =
    Çıkmasına { $days ->
        [one] { $days } gün
       *[other] { $days } gün
    }, { $hours ->
        [one] { $hours } saat
       *[other] { $hours } saat
    }, { $minutes ->
        [one] { $minutes } dakika
       *[other] { $minutes } dakika
    } ve { $seconds ->
        [one] { $seconds } saniye
       *[other] { $seconds } saniye
    } kaldı
release-countdown-days = { $count ->
        [one] Gün
       *[other] Gün
    }
release-countdown-hours = { $count ->
        [one] Saat
       *[other] Saat
    }
release-countdown-minutes = { $count ->
        [one] Dakika
       *[other] Dakika
    }
release-countdown-seconds = { $count ->
        [one] Saniye
       *[other] Saniye
    }
artist-filter-all = Tümü
artist-filter-singles = Tekliler
artist-filter-eps = EP'ler
artist-appears-on = Yer aldığı yayınlar
artist-playlists = Çalma listeleri
album-also-like = Bunları da sevebilirsin
album-more-by = { $artist } sanatçısından daha fazlası
album-similar-artists = Benzer sanatçılar
album-label = ℗ { $label }
album-disc = Disk { $number }
album-disc-work = Disk { $number } · { $work }
album-other-tracks = Diğer parçalar

# user profile page
user-eyebrow = Profil
user-followers =
    { $count ->
       *[other] { $value } takipçi
    }
user-following =
    { $count ->
       *[other] { $value } takip ediliyor
    }
user-playlists = Herkese açık çalma listeleri
user-playlists-empty = Henüz herkese açık çalma listesi yok

# home page
home-quick-picks = Hızlı seçimler
home-quick-picks-empty = Birkaç şarkı beğen, burada görünsünler
home-recently-added = Son eklenenler
home-newest-releases = En yeni yayınlar
home-recently-played = Son çalınanlar
home-most-played = En çok dinlenenler
home-favorite-albums = Favori albümler
home-artists = Sanatçılar
home-collection-albums = Koleksiyonundaki albümler

# powerbar (quick search)
powerbar-title = Hızlı arama
powerbar-open = Aç
powerbar-queue = Sıraya ekle
powerbar-song = Şarkıya git

# search page
search-placeholder = Ne dinlemek istersin?
search-browse = Göz at
search-submit = Ara
search-open-link = Bağlantıyı Musicat'ta aç
search-recent = Son aramalar
search-forget = Geçmişten kaldır
genre-empty = Burada henüz gösterilecek bir şey yok
genre-featured = Öne çıkanlar
search-best-match = En iyi eşleşme
search-no-matches = Eşleşme yok
search-results = Sonuçlar
search-artists = Sanatçılar
search-albums-playlists = Albümler ve çalma listeleri
search-tag = { $kind } ·
search-saved =
    { $count ->
       *[other] Kitaplıkta { $count } şarkı
    }

# song page
song-eyebrow = Şarkı
song-view-album = Albümü gör
song-on-album = { $album } albümünde
song-similar = Benzer şarkılar
song-yours = Sana özel
song-yours-plays = { $count ->
    [one] Bir kez çalındı
   *[other] { $count } kez çalındı
}
song-yours-liked = Beğenme tarihi: { $date }
song-yours-playlists = { $count ->
    [one] Çalma listende
   *[other] Çalma listelerinde
}
song-show-in-folder = Klasörde göster
song-album-artist = Albüm sanatçısı
song-streams-count = { $count ->
    [one] { $shown } dinlenme
   *[other] { $shown } dinlenme
}
song-position = Sıra
song-label = Etiket
song-disc-track = Disk { $disc }, parça { $track }
song-track = Parça { $track }
song-credits = Katkıda bulunanlar
song-description = Açıklama
song-fan-plays = { $count ->
    [one] { $shown } dinlenme
   *[other] { $shown } dinlenme
}
song-performed-by = Seslendiren
song-credits-performance = İcracılar
song-credits-writing = Beste ve söz
song-credits-production = Yapım ve mühendislik
song-credits-sources = Kaynaklar
song-role-main-artist = Ana sanatçı
song-role-featured-artist = Öne çıkan sanatçı
song-role-performer = İcracı
song-role-remixer = Yeniden düzenleyen
song-role-actor = Oyuncu
song-role-conductor = Şef
song-role-orchestra = Orkestra
song-role-composer = Besteci
song-role-lyricist = Söz yazarı
song-role-writer = Yazar
song-role-arranger = Düzenleyen
song-role-producer = Yapımcı
song-role-co-producer = Ortak yapımcı
song-role-mixing-engineer = Mix mühendisi
song-role-mastering-engineer = Mastering mühendisi
song-role-recording-engineer = Kayıt mühendisi
song-role-engineer = Mühendis
song-role-publisher = Yayıncı
song-role-assistant-engineer = Yardımcı mühendis
song-role-executive-producer = Yönetici yapımcı
song-role-vocalist = Vokal
song-role-background-vocalist = Arka vokal
song-role-programmer = Programlama
song-role-soloist = Solist
song-role-choir = Koro
song-role-chorus-master = Koro şefi
song-role-concertmaster = Konzertmeister
song-tempo = Tempo
song-language = Dil
song-explicit = Müstehcen
song-local = Yerel dosya
artist-about = Sanatçı hakkında
artist-about-fallback = Sanatçının popüler şarkılarını ve yayınlarını keşfet.
artist-about-open = Sanatçıya git
song-copyright = © { $notice }
track-row-name = { $artists } – { $title }

# tags
tags-edit-title = Etiketleri düzenle
tags-sheet-song = Şarkı
tags-sheet-album = Albüm
tags-sheet-details = Ayrıntılar
tags-title = Başlık
tags-artist = Sanatçı
tags-artists = Sanatçılar
tags-add-artist = Sanatçı ekle
tags-remove-artist = Bu sanatçıyı kaldır
tags-track = Parça numarası
tags-track-total = Yayındaki parça sayısı
tags-disc = Disk numarası
tags-disc-total = Yayındaki disk sayısı
tags-album = Albüm
tags-album-artist = Albüm sanatçısı
tags-album-artists = Albüm sanatçıları
tags-year = Yıl
tags-genre = Tür
tags-composer = Besteci
tags-publisher = Yayıncı
tags-isrc = ISRC
tags-comment = Yorum
tags-keep-dates = Dosya tarihini koru
releases-eyebrow = Takip ettiğin sanatçılardan
releases-checking = { $total } sanatçıdan { $done } tanesi denetlendi
releases-filters = Yayın türleri
releases-filter-albums = Albümler
releases-filter-singles = Tekliler ve EP'ler
releases-filter-compilations = Derlemeler
releases-filter-appears-on = Yer aldığı yayınlar
releases-empty = Bu dönemde takip ettiğin sanatçılardan yeni yayın yok.
releases-no-artists = Yeni yayınlarını burada görmek için sanatçıları takip et.
releases-filtered = Bu türlerde yayın yok.
releases-not-loaded = Yeni yayınlar yüklenemedi.
releases-load-more = Daha fazla yükle
releases-this-week = Bu hafta
releases-last-week = Geçen hafta
releases-month = { $month ->
    [1] Ocak
    [2] Şubat
    [3] Mart
    [4] Nisan
    [5] Mayıs
    [6] Haziran
    [7] Temmuz
    [8] Ağustos
    [9] Eylül
    [10] Ekim
    [11] Kasım
   *[12] Aralık
}
releases-month-year = { releases-month } { $year }
releases-unsupported = Bu servis henüz Yeni yayınları desteklemiyor.
releases-guest = Yeni yayınlar konuk modda kullanılamaz. Oturum açılmadan Musicat hangi sanatçıları takip ettiğini göremez.
releases-offline = Yeni yayınları yüklemeyi tamamlamak için yeniden bağlan.
releases-incomplete = Bazı sanatçıların yayınları yüklenemedi.
