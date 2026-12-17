# queue panel
queue-title = Очередь
queue-history = История
queue-now-playing = Сейчас играет
queue-from = Из
queue-from-radio = Радио: { $name }
queue-next-in-queue = Следующие в очереди
queue-up-next = Далее
queue-reset = Сбросить
queue-clear = Очистить
queue-added-by = Добавил(а): { $name }
queue-empty = Очередь пуста
queue-similar = Похожие треки
queue-radio = Автовоспроизведение похожих треков
queue-recommended = Рекомендовано умным перемешиванием
queue-return-playing = К текущему треку

# player bar
player-nothing-playing = Ничего не играет
player-shuffle = Перемешать
player-repeat = Повтор
player-repeat-all = Повторять всё
player-repeat-one = Повторять трек
player-mute = Выключить звук
player-unmute = Включить звук
player-previous = Предыдущий трек
player-next = Следующий трек
player-fullscreen = Сейчас играет
player-fullscreen-leave = Закрыть «Сейчас играет»
player-time-left = -{ $time }
player-time-left-spoken = Осталось { $time }
devices-this-computer = Этот компьютер
devices-connecting = Подключение…
devices-jam-host = Организатор
devices-jam-you = Вы
devices-jam-remove = Убрать
devices-jam-remove-member = Убрать { $name }
player-sessions = Слушать вместе
devices-session-start = Начать сессию
devices-session-join = Присоединиться к сессии…
devices-session-join-title = Присоединиться к сессии
devices-session-join-detail = Введите код, которым с вами поделились
devices-session-join-confirm = Присоединиться
devices-session-code = Код сессии
devices-session-code-menu = Показать код сессии
devices-session-code-title = Код вашей сессии
devices-session-code-detail = Присоединиться по этому коду может любой, кто вошёл в { $provider }
devices-session-code-close = Готово
devices-session-copy = Скопировать код
devices-session-leave = Покинуть сессию
devices-session-end = Завершить сессию
devices-session-reconnecting = Переподключение…
devices-session-people = { $count ->
    [one] { $count } человек в этой сессии
    [few] { $count } человека в этой сессии
   *[many] { $count } человек в этой сессии
    }
fullscreen-artwork = Обложка
fullscreen-panels = Экраны «Сейчас играет»

# play button
play-pause = Пауза
play-resume = Продолжить
signal-path-codec-alac = ALAC
signal-path-codec-pcm = PCM
signal-path-codec-other = Другой кодек

# comments
comments-title = Комментарии
comments-nothing = Включите что-нибудь, чтобы почитать, что о нём пишут слушатели
comments-unsupported = У сервиса этой песни нет комментариев
comments-failed = Не удалось загрузить комментарии
comments-empty = Эту песню ещё никто не прокомментировал
comments-loading = Загружаем ещё комментарии…
comments-row = { $name }: { $text }
comments-row-at = { $name } на { $time }: { $text }
comments-play-from = Включить с { $time }
comments-artist = Исполнитель
comments-replies = { $count ->
    [one] { $count } ответ
    [few] { $count } ответа
   *[other] { $count } ответов
}
comments-replies-hide = Скрыть ответы
comments-replies-more = Ещё ответы
comments-read-more = Читать дальше
comments-loading-replies = Загружаем ответы…
comments-likes = { $count ->
    [one] { $count } лайк
    [few] { $count } лайка
   *[other] { $count } лайков
}
comments-age-minutes = { $count ->
    [one] { $count } минуту назад
    [few] { $count } минуты назад
   *[other] { $count } минут назад
}
comments-age-hours = { $count ->
    [one] { $count } час назад
    [few] { $count } часа назад
   *[other] { $count } часов назад
}
comments-age-days = { $count ->
    [one] { $count } день назад
    [few] { $count } дня назад
   *[other] { $count } дней назад
}
comments-age-weeks = { $count ->
    [one] { $count } неделю назад
    [few] { $count } недели назад
   *[other] { $count } недель назад
}
comments-age-months = { $count ->
    [one] { $count } месяц назад
    [few] { $count } месяца назад
   *[other] { $count } месяцев назад
}
comments-age-years = { $count ->
    [one] { $count } год назад
    [few] { $count } года назад
   *[other] { $count } лет назад
}

# lyrics
lyrics-title = Текст
lyrics-idle = Включите трек, чтобы увидеть текст
lyrics-loading = Ищем текст…
lyrics-missing = Текста не нашлось, извините!
lyrics-instrumental = Эта песня инструментальная
lyrics-failed = Не удалось связаться со службой текстов
lyrics-follow = Снова следовать за песней
lyrics-copy = Копировать текст
lyrics-source = Текст из { $source }
lyrics-source-local = Текст из локального файла
lyrics-writers = Авторы: { $writers }
lyrics-instrumental-break = Инструментальный проигрыш
