//! Слой интерфейса на Slint.
//!
//! Экран блокировки (одно окно): точки PIN + встроенная клавиатура + автовход.
//! Биометрия запускается в ОТДЕЛЬНОМ потоке (op.get() блокирующий) и результат
//! возвращается в UI-поток через slint::invoke_from_event_loop. Флаг «идёт» защищает
//! от повторных запросов (иначе дедлок/зависание).

slint::include_modules!();

mod anim_cache;
mod anim_playback;
// 0.7.0 — публичный: src/settings.rs использует clamp_interval и
// INTERVAL_DEFAULT_SECS (единый источник правды клампа 2..100).
pub mod slideshow;

use anim_cache::{AnimFrame, AnimFramesCache, ANIM_CACHE_MAX_BYTES};
use anim_playback::{effective_delay_ms, AnimPlayback};
use slideshow::{
    any_favorite, clamp_interval, is_animated_ext, AnimEvent, Slideshow, SlideshowOrder, Step,
};

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::core::ports::{AuthOutcome, Authenticator, FavoritesStore};
use crate::security::SecurityService;

/// 4.3e — следующий индекс при авто-скипе битого файла.
/// dir = +1 (вперёд) или −1 (назад). Без зацикливания: клампим по границам,
/// возвращаем −1, если вышли за край (сигнал «годных больше нет»).
/// Чистая функция на уровне модуля — легко тестировать без UI.
pub fn next_valid_index(next_index: i32, dir: i32, count: i32) -> i32 {
    if count <= 0 {
        return -1;
    }
    let ni = next_index + dir;
    if ni < 0 || ni >= count {
        -1 // край списка — дальше годных нет
    } else {
        ni
    }
}

/// 4.4a — режим листания в просмотрщике (per-project, хранится в сессии).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavMode {
    /// До края: на первом/последнем фото стоп (не заворачиваем).
    Edge,
    /// Циклично: на границе заворачиваем на противоположный край.
    Cycle,
    /// Случайный порядок: next/prev выбирают случайный кадр из всего списка.
    Random,
}

impl NavMode {
    /// Обратно в строку для сохранения в сессию.
    pub fn as_str(&self) -> &'static str {
        match self {
            NavMode::Edge => "edge",
            NavMode::Cycle => "cycle",
            NavMode::Random => "random",
        }
    }
}

/// Разбор режима из строки сессии: "edge" | "cycle" | "random".
/// Пустая строка (старые JSON без поля) и неизвестные значения → Edge
/// (по умолчанию — самое предсказуемое, чинит «прыжок в конец»).
/// Реализуем стандартный трейт FromStr (идиоматично, как советует clippy).
impl std::str::FromStr for NavMode {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "cycle" => NavMode::Cycle,
            "random" => NavMode::Random,
            _ => NavMode::Edge,
        })
    }
}

/// 4.4a — следующий индекс листания по режиму (edge/cycle).
/// cur — текущий индекс, dir — +1 (next) / −1 (prev), count — размер списка.
/// Возвращает Some(новый индекс) или None (стоп: в edge-режиме дошли до края).
/// Чистая функция — легко тестировать без UI.
///   • edge:  cur+dir; за границей [0, count) → None (стоим на месте).
///   • cycle: cur+dir с заворачиванием (0−1 → count−1; count−1+1 → 0).
/// 4.4c-3 — broken: индексы битых файлов; навигация их ПРОПУСКАЕТ (шагает
/// дальше, не грузя заведомо битое). Битые исключены из листания во всех
/// режимах — иначе random постоянно попадал в битые серии (миниатюра битого
/// мелькала, скип уводил на другой кадр).
/// Random-режим обрабатывает nav_random_next (шаг по перемешанному списку).
pub fn nav_next(
    cur: i32,
    count: i32,
    dir: i32,
    mode: NavMode,
    broken: &std::collections::HashSet<i32>,
) -> Option<i32> {
    if count <= 0 {
        return None; // пустой список — листать нечего
    }
    match mode {
        NavMode::Edge => {
            let mut ni = cur + dir;
            loop {
                if ni < 0 || ni >= count {
                    return None; // край — стоп, не переходим
                }
                if !broken.contains(&ni) {
                    return Some(ni); // годное — сюда
                }
                ni += dir; // битое — шагаем дальше в том же направлении
            }
        }
        NavMode::Cycle => {
            // Заворачиваем и шагаем, пока не найдём годное (или не обойдём всё).
            let mut ni = cur + dir;
            for _ in 0..count {
                if ni >= count {
                    ni = 0;
                } else if ni < 0 {
                    ni = count - 1;
                }
                if !broken.contains(&ni) {
                    return Some(ni);
                }
                ni += dir;
            }
            None // весь список битый — стоп
        }
        // 4.4c — random идёт по перемешанному списку (см. nav_random_next);
        // сюда не попадаем, но вернуть что-то безопасное нужно для полноты.
        NavMode::Random => {
            let ni = cur + dir;
            if ni < 0 || ni >= count {
                None
            } else {
                Some(ni)
            }
        }
    }
}

/// 4.4c — перемешанный порядок индексов [0..count): биекция, каждый индекс
/// ровно один раз (идея заказчика: «мешаем номера и листаем по списку»).
/// Порядок фиксируется ОДИН раз при включении random — поэтому «назад»
/// честно возвращает предыдущее просмотренное фото, а не новый случайный.
pub fn shuffled_order(count: i32) -> Vec<i32> {
    use rand::seq::SliceRandom;
    let mut v: Vec<i32> = (0..count.max(0)).collect();
    v.shuffle(&mut rand::thread_rng());
    v
}

/// 4.4c — шаг по перемешанному списку (random-режим).
/// order — перестановка индексов фото; pos — текущая ПОЗИЦИЯ в списке;
/// dir — +1 (next) / −1 (prev) по СПИСКУ. Возвращает Some((новая позиция,
/// индекс фото)) или None (дошли до края списка — стоп, как в edge).
/// 4.4c-3 — broken: битые позиции списка ПРОПУСКАЕМ (шагаем дальше, пока
/// не найдём годное) — random больше не попадает в битые серии.
/// Чистая функция — легко тестировать.
pub fn nav_random_next(
    order: &[i32],
    pos: i32,
    dir: i32,
    broken: &std::collections::HashSet<i32>,
) -> Option<(i32, i32)> {
    let len = order.len() as i32;
    if len <= 0 {
        return None; // пустой список — листать нечего
    }
    let mut np = pos + dir;
    while np >= 0 && np < len {
        let photo = order[np as usize];
        if !broken.contains(&photo) {
            return Some((np, photo)); // годное — сюда
        }
        np += dir; // битое — следующая позиция списка
    }
    None // край перемешанного списка — стоп
}

/// 4.4c-4 — соседи для ПРЕДЗАГРУЗКИ по текущему порядку листания.
/// Возвращает до `radius` индексов фото в каждую сторону:
///   • обычный порядок (edge/cycle): index±1..radius;
///   • random: фото с позиций shuffle_pos±1..radius ПЕРЕМЕШАННОГО списка
///     (раньше грузили линейных index±1 — в random это чужие кадры, и их
///     результат перебивал текущий: «чёткое само меняется на иное»).
/// broken-индексы пропускаем (заведомо битые — не тратим время воркера).
/// Чистая функция — легко тестировать.
pub fn preload_neighbors(
    index: i32,
    count: i32,
    radius: i32,
    order: Option<&[i32]>,
    shuffle_pos: i32,
    broken: &std::collections::HashSet<i32>,
) -> Vec<i32> {
    let mut out = Vec::new();
    if count <= 0 {
        return out;
    }
    for step in 1..=radius.max(0) {
        for dir in [1, -1] {
            let photo = match order {
                // random: сосед = фото с соседней ПОЗИЦИИ перемешанного списка.
                Some(ord) => {
                    let np = shuffle_pos + dir * step;
                    match ord.get(np.max(0) as usize) {
                        Some(&p) if np >= 0 && np < ord.len() as i32 => p,
                        _ => continue, // край списка — нет соседа
                    }
                }
                // обычный порядок: линейный сосед.
                None => {
                    let ni = index + dir * step;
                    if ni < 0 || ni >= count {
                        continue; // край — нет соседа
                    }
                    ni
                }
            };
            if photo < 0 || photo >= count || broken.contains(&photo) {
                continue; // битое или вне списка — не грузим
            }
            out.push(photo);
        }
    }
    out
}

/// 4.3g — кламп смещения фото «край в край» ПО КАРТИНКЕ (contain-fit).
/// Элемент Image имеет размер vp*zoom, но картинка вписана (contain) и у
/// узких/широких фото МЕНЬШЕ элемента. Кламп по элементу позволял утащить
/// фото целиком за экран (чёрный экран). Считаем реальный размер картинки:
/// scale = min(vp_w/iw, vp_h/ih) — во сколько раз вписана картинка при zoom=1;
/// размер картинки на экране = iw * scale * zoom. Если картинка по оси меньше
/// viewport — двигать нельзя (max=0), иначе max = (size − vp)/2.
/// Чистая функция — легко тестировать.
pub fn clamp_offset(
    offset: f32,
    zoom: f32,
    viewport: f32,
    img: f32,
    other_img: f32,
    other_vp: f32,
) -> f32 {
    // Размер картинки по этой оси при вписывании (contain) и текущем zoom.
    let contain_scale = if img > 0.0 && other_img > 0.0 {
        (viewport / img).min(other_vp / other_img)
    } else {
        1.0
    };
    let size = img * contain_scale * zoom;
    let max = ((size - viewport) / 2.0).max(0.0);
    offset.clamp(-max, max)
}

/// 4.7a-fix4 — задержка кадра в МИЛЛИСЕКУНДАХ из дроби `image::Delay`.
///
/// Контракт единиц: `numer_denom_ms()` крейта image отдаёт числитель и
/// знаменатель дроби, значение которой УЖЕ миллисекунды (кадр GIF «три
/// сотых секунды» → (30, 1) = 30 мс; см. `impl From<Delay> for Duration`
/// в крейте — ratio идёт прямо в `from_millis`). Ошибка 4.7a: умножение
/// на 1000 трактовало дробь как СЕКУНДЫ → кадр 30 мс спал 30 СЕКУНД,
/// «GIF замер на первом кадре». Защиты: нулевой знаменатель → 100 мс
/// (кадр без задержки), минимум 20 мс (не мгновенный проскок); длинные
/// паузы НЕ режем — это легитимные кадры-паузы GIF.
pub fn anim_delay_ms((numer, denom): (u32, u32)) -> u64 {
    if denom == 0 {
        return 100;
    }
    (numer as u64 / denom as u64).max(20)
}

/// Выводит окно приложения на передний план и даёт ему фокус (только Windows).
///
/// Системное окно Windows Hello всплывает активным поверх окна, которое вызвало запрос.
/// Поэтому перед биометрией поднимаем наше окно, чтобы Hello сразу получал фокус и палец
/// можно было приложить без клика мышкой.
#[cfg(windows)]
fn bring_window_to_foreground(ui: &LockScreen) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::Input::KeyboardAndMouse::{SetActiveWindow, SetFocus};
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, SetForegroundWindow,
        ShowWindow, SW_SHOW,
    };

    let handle = ui.window().window_handle();
    let raw = match handle.window_handle() {
        Ok(r) => r,
        Err(_) => return,
    };
    if let RawWindowHandle::Win32(win32) = raw.as_raw() {
        let hwnd = HWND(win32.hwnd.get() as *mut _);
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);

            // Трюк AttachThreadInput: временно «подключаем» ввод нашего потока
            // к потоку текущего переднего окна, чтобы SetForegroundWindow прошёл.
            let our_thread = GetCurrentThreadId();
            let fg = GetForegroundWindow();
            let mut fg_pid = 0u32;
            let fg_thread = if fg.0.is_null() {
                0
            } else {
                GetWindowThreadProcessId(fg, Some(&mut fg_pid as *mut u32))
            };

            let attached = if fg_thread != 0 && fg_thread != our_thread {
                AttachThreadInput(our_thread, fg_thread, true).as_bool()
            } else {
                false
            };

            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetActiveWindow(hwnd);
            let _ = SetFocus(Some(hwnd));

            if attached {
                let _ = AttachThreadInput(our_thread, fg_thread, false);
            }
        }
    }
}

#[cfg(not(windows))]
fn bring_window_to_foreground(_ui: &LockScreen) {}

/// Результат попытки входа.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockResult {
    Granted,
    Denied,
}

/// Контроллер экрана блокировки: связывает UI с сервисом безопасности.
pub struct LockController {
    service: Arc<SecurityService>,
    granted: Mutex<bool>,
}

impl LockController {
    pub fn new(pin_file: PathBuf) -> Self {
        Self {
            service: Arc::new(SecurityService::new(pin_file)),
            granted: Mutex::new(false),
        }
    }

    pub fn has_pin(&self) -> bool {
        self.service.has_pin()
    }

    /// Проверка PIN (при входе). Синхронная, но быстрая — можно в UI-потоке.
    pub fn verify_pin(&self, pin: &str) -> LockResult {
        match self.service.verify_pin(pin) {
            Ok(AuthOutcome::Granted) => {
                *self.granted.lock().unwrap() = true;
                LockResult::Granted
            }
            _ => LockResult::Denied,
        }
    }

    /// Создание PIN (при первом запуске). Валидация внутри сервиса.
    pub fn create_pin(&self, pin: &str) -> Result<(), String> {
        self.service.set_pin(pin).map_err(|e| e.to_string())
    }

    /// Биометрия (Windows Hello). БЛОКИРУЮЩАЯ — вызывать только в отдельном потоке.
    pub fn biometric(&self) -> LockResult {
        match self.service.authenticate_biometric() {
            Ok(AuthOutcome::Granted) => {
                *self.granted.lock().unwrap() = true;
                LockResult::Granted
            }
            _ => LockResult::Denied,
        }
    }

    pub fn is_granted(&self) -> bool {
        *self.granted.lock().unwrap()
    }
}

/// Запускает экран блокировки и блокирует поток до успешного входа.
pub fn run_lock_screen(controller: Arc<LockController>) -> Result<(), slint::PlatformError> {
    let ui = LockScreen::new()?;

    let creating = !controller.has_pin();
    ui.set_has_pin(!creating);
    ui.set_status_text(if creating {
        "Photo Explorer — создайте PIN".into()
    } else {
        "Photo Explorer".into()
    });
    #[cfg(windows)]
    ui.set_biometric_available(true);
    #[cfg(not(windows))]
    ui.set_biometric_available(false);

    // Состояние ввода PIN (живёт в UI-потоке, Rc безопасен).
    let entered = Rc::new(RefCell::new(String::new()));
    let max_len = 4usize;

    // Флаг «биометрия идёт» — защита от повторных запросов (дедлок).
    let biometric_in_progress = Arc::new(AtomicBool::new(false));

    /// Запускает биометрию в фоновом потоке; результат обрабатывается в UI-потоке.
    /// Если проверка уже идёт — игнорирует вызов.
    fn request_biometric(
        controller: &Arc<LockController>,
        ui_weak: slint::Weak<LockScreen>,
        flag: &Arc<AtomicBool>,
    ) {
        // Защита от повторного запуска: если уже идёт — выходим.
        if flag
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        // Поднимаем наше окно на передний план, чтобы системное окно Windows Hello
        // всплыло активным (палец можно приложить без клика мышкой).
        if let Some(w) = ui_weak.upgrade() {
            bring_window_to_foreground(&w);
        }
        let controller = controller.clone();
        let flag = flag.clone();
        let ui_weak = ui_weak.clone();
        std::thread::spawn(move || {
            let result = controller.biometric();
            // Возвращаем результат в UI-поток.
            let ui_weak = ui_weak.clone();
            let flag = flag.clone();
            let _ = slint::invoke_from_event_loop(move || {
                flag.store(false, Ordering::SeqCst);
                if let Some(w) = ui_weak.upgrade() {
                    match result {
                        LockResult::Granted => {
                            let _ = w.hide();
                        }
                        LockResult::Denied => {
                            w.set_error_text("Биометрия отклонена или недоступна".into());
                        }
                    }
                }
            });
        });
    }

    // Колбэк «Войти по PIN» — показать встроенную клавиатуру.
    {
        let ui_weak = ui.as_weak();
        ui.on_enter_pin(move || {
            if let Some(w) = ui_weak.upgrade() {
                w.set_show_keyboard(true);
                w.set_error_text("".into());
            }
        });
    }

    // Счётчик неверных попыток PIN. После 3 — приложение закрывается.
    let failed_attempts = Arc::new(AtomicU32::new(0));
    const MAX_ATTEMPTS: u32 = 3;

    // Колбэк нажатия цифры — накопление + автовход на 4-й цифре.
    {
        let ctrl = controller.clone();
        let ui_weak = ui.as_weak();
        let entered = entered.clone();
        let failed_attempts = failed_attempts.clone();
        ui.on_digit_pressed(move |digit| {
            let mut buf = entered.borrow_mut();
            if buf.len() < max_len {
                buf.push(char::from_digit(digit as u32, 10).unwrap_or('0'));
            }
            let count = buf.len() as i32;
            if let Some(w) = ui_weak.upgrade() {
                w.set_entered_count(count);
                w.set_error_text("".into());
            }
            // На 4-й цифре — проверяем (автовход).
            if buf.len() == max_len {
                let pin = buf.clone();
                let creating = !ctrl.has_pin();
                if creating {
                    match ctrl.create_pin(&pin) {
                        Ok(()) => {
                            if let Some(w) = ui_weak.upgrade() {
                                w.set_status_text("PIN создан. Войдите по PIN.".into());
                                w.set_error_text("".into());
                                w.set_entered_count(0);
                            }
                            *buf = String::new();
                        }
                        Err(e) => {
                            if let Some(w) = ui_weak.upgrade() {
                                w.set_error_text(e.into());
                                w.set_entered_count(0);
                            }
                            *buf = String::new();
                        }
                    }
                } else {
                    match ctrl.verify_pin(&pin) {
                        LockResult::Granted => {
                            // Успех — сбрасываем счётчик неверных попыток.
                            failed_attempts.store(0, Ordering::SeqCst);
                            if let Some(w) = ui_weak.upgrade() {
                                let _ = w.hide();
                            }
                        }
                        LockResult::Denied => {
                            let attempts = failed_attempts.fetch_add(1, Ordering::SeqCst) + 1;
                            let left = MAX_ATTEMPTS.saturating_sub(attempts);
                            if left == 0 {
                                // Лимит исчерпан — закрываем приложение.
                                if let Some(w) = ui_weak.upgrade() {
                                    w.set_error_text("Слишком много попыток. Закрытие.".into());
                                }
                                slint::quit_event_loop().ok();
                            } else if let Some(w) = ui_weak.upgrade() {
                                w.set_error_text(
                                    format!("Неверный PIN. Осталось попыток: {left}").into(),
                                );
                                w.set_entered_count(0);
                            }
                            *buf = String::new();
                        }
                    }
                }
            }
        });
    }

    // Колбэк стирания.
    {
        let ui_weak = ui.as_weak();
        let entered = entered.clone();
        ui.on_backspace(move || {
            let mut buf = entered.borrow_mut();
            buf.pop();
            if let Some(w) = ui_weak.upgrade() {
                w.set_entered_count(buf.len() as i32);
                w.set_error_text("".into());
            }
        });
    }

    // Колбэк «Назад» — спрятать клавиатуру, вернуться на главный экран блокировки.
    {
        let ui_weak = ui.as_weak();
        let entered = entered.clone();
        ui.on_back_to_main(move || {
            let mut buf = entered.borrow_mut();
            buf.clear();
            if let Some(w) = ui_weak.upgrade() {
                w.set_show_keyboard(false);
                w.set_entered_count(0);
                w.set_error_text("".into());
            }
        });
    }

    // Колбэк «Отпечаток пальца» — ручной повтор (уважает флаг «идёт»).
    {
        let ctrl = controller.clone();
        let ui_weak = ui.as_weak();
        let flag = biometric_in_progress.clone();
        ui.on_biometric(move || {
            request_biometric(&ctrl, ui_weak.clone(), &flag);
        });
    }

    // Автозапрос биометрии при старте УБРАН намеренно: SetForegroundWindow из фона
    // блокируется Windows (защита от кражи фокуса), и системный диалог Hello всплывал бы в фоне.
    // Биометрия запускается только по клику пользователя по кнопке «Отпечаток пальца» —
    // тогда наше окно уже активно (input-driven foreground), и Hello всплывает поверх активным.
    // UX: «Запустил → Кликнул Отпечаток → Приложил → Зашёл».

    ui.run()
}

/// Запускает главный экран галереи.
pub fn run_gallery() -> Result<(), slint::PlatformError> {
    use crate::core::models::{Photo, ScanMode, Session, SessionSummary};
    use crate::core::ports::{PhotoScanner, SessionStore, ThumbnailProvider};
    use crate::scanner::FileSystemScanner;
    use crate::session::{fingerprint_of, JsonSessionStore};
    use crate::thumbnails::FileSystemThumbnailProvider;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 4.7 — подпись даты открытия сессии для человека («2026-10-29 10:30»).
    fn opened_label(secs: u64) -> String {
        let (y, mo, d, h, mi, _s) = crate::logging::epoch_to_local(secs as i64);
        format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}")
    }

    /// 4.7g — обновляет список сессий на стартовом экране из хранилища.
    /// Карточки получают обложку (миниатюра первого фото из дискового кэша —
    /// мгновенно, без декодирования оригиналов) и счётчик фото.
    fn refresh_session_list(
        store: &JsonSessionStore,
        thumbs: &Arc<FileSystemThumbnailProvider>,
        ui_weak: &slint::Weak<GalleryScreen>,
    ) {
        let summaries: Vec<SessionSummary> = match store.summaries() {
            Ok(list) => list,
            Err(e) => {
                log::error!("sessions: не удалось прочитать index.json: {e}");
                return;
            }
        };
        if let Some(w) = ui_weak.upgrade() {
            let items: Vec<SessionItem> = summaries
                .into_iter()
                .map(|s| {
                    // Обложка: миниатюра первого фото (кэш на диске — быстро).
                    let cover = s.cover_path.as_ref().map(|p| {
                        let photo = Photo {
                            path: p.clone(),
                            file_name: p
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default(),
                            size_bytes: 0,
                            modified: 0,
                        };
                        match thumbs.thumbnail(&photo) {
                            Ok(t) => {
                                let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(
                                    t.width, t.height,
                                );
                                let pixels = buf.make_mut_slice();
                                for (dst, chunk) in pixels.iter_mut().zip(t.data.as_chunks::<4>().0)
                                {
                                    dst.r = chunk[0];
                                    dst.g = chunk[1];
                                    dst.b = chunk[2];
                                    dst.a = chunk[3];
                                }
                                slint::Image::from_rgba8(buf)
                            }
                            Err(_) => slint::Image::default(),
                        }
                    });
                    SessionItem {
                        id: s.id.into(),
                        name: s.name.into(),
                        folder: s.folder.to_string_lossy().to_string().into(),
                        opened_label: opened_label(s.last_opened).into(),
                        is_project: s.is_project,
                        photo_count: s.photo_count as i32,
                        cover: cover.unwrap_or_default(),
                    }
                })
                .collect();
            w.set_session_list(slint::ModelRc::new(slint::VecModel::from(items)));
        }
    }

    /// Этап 2 — обновляет сетку «Избранное» из персистентного хранилища.
    /// Миниатюры — из дискового кэша (мгновенно, как обложки сессий);
    /// недоступные пути — карточки-заглушки с пометкой «⚠ файл не найден»
    /// (is-broken=true): НЕ исчезают, чистятся только кнопкой prune.
    fn refresh_favorites_list(
        favorites: &std::rc::Rc<crate::favorites::JsonFavoritesStore>,
        thumbs: &Arc<FileSystemThumbnailProvider>,
        ui_weak: &slint::Weak<GalleryScreen>,
    ) {
        let items = favorites.items();
        let missing = items.iter().filter(|it| !it.path.exists()).count();
        if let Some(w) = ui_weak.upgrade() {
            let list: Vec<ThumbItem> = items
                .iter()
                .map(|it| {
                    let photo = Photo {
                        path: it.path.clone(),
                        file_name: it
                            .path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default(),
                        size_bytes: 0,
                        modified: 0,
                    };
                    if !it.path.exists() {
                        // Путь недоступен: карточка-пометка, не исчезает.
                        return thumb_item_from(placeholder_for(&it.path), true);
                    }
                    match thumbs.thumbnail(&photo) {
                        Ok(t) => thumb_item_from(t, false),
                        Err(_) => thumb_item_from(placeholder_for(&it.path), true),
                    }
                })
                .collect();
            w.set_favorites_list(slint::ModelRc::new(slint::VecModel::from(list)));
            w.set_favorites_missing(missing as i32);
        }
    }

    /// LRU-кэш полных изображений в памяти: путь -> (RGBA-данные, ширина, высота).
    type ViewerCache = lru::LruCache<std::path::PathBuf, (Vec<u8>, u32, u32)>;

    /// Безопасно берёт блокировку даже у отравленного (poisoned) мьютекса.
    /// Если фоновый поток паниковал, мьютекс становится отравленным и обычный
    /// `.unwrap()` каскадно ронял бы весь UI. Здесь мы сознательно достаём
    /// данные из отравленной блокировки — лучше показать устаревшее состояние,
    /// чем уронить приложение.
    fn lock_or_recover<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    let ui = GalleryScreen::new()?;
    // Окно остаётся обычным оконным приложением. На весь экран разворачивается
    // только само фото в режиме просмотра — через overlay-слой в lock.slint
    // (Rectangle с фоном #000000ee на весь parent). Разворачивать всё окно
    // не нужно: заказчик хочет обычное окно + полноэкранный просмотр фото.

    // Сканер и поставщик миниатюр.
    // 4.7L — кэш миниатюр ПЕРЕНЕСЁН из %TEMP% в %LOCALAPPDATA%/photo_explorer/thumbs:
    // Windows регулярно чистит TEMP (Storage Sense/перезагрузки) — кэш «остывал»,
    // и старый проект открывался с дырявым кэшем (дикие тормоза на полном декоде).
    // AppData система не трогает — кэш живёт вечно, старый проект = чистое чтение.
    let cache_dir = dirs::data_local_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("photo_explorer")
        .join("thumbs");
    let scanner = Arc::new(FileSystemScanner::new());
    let thumbs = Arc::new(FileSystemThumbnailProvider::new(cache_dir, 160));
    // 4.7L — старый кэш из %TEMP% не теряем: переносим файлы в новое место
    // (одноразовая миграция при запуске; ошибки тихие — файл просто построится заново).
    {
        let old = std::env::temp_dir().join("photo_explorer_thumbs_cache");
        if old.is_dir() {
            let mut moved = 0usize;
            if let Ok(entries) = std::fs::read_dir(&old) {
                for entry in entries.flatten() {
                    let from = entry.path();
                    if from.extension().map(|e| e == "png").unwrap_or(false)
                        && std::fs::rename(&from, thumbs.cache_dir().join(entry.file_name()))
                            .is_ok()
                    {
                        moved += 1;
                    }
                }
            }
            if moved > 0 {
                log::info!("thumbs: миграция кэша из TEMP — перенесено {moved} PNG");
            }
            let _ = std::fs::remove_dir(&old);
        }
    }

    // Список Photo (с путями к оригиналам) — нужен для viewer. Arc<Mutex> — доступ из потоков.
    let photos: Arc<Mutex<Vec<Photo>>> = Arc::new(Mutex::new(Vec::new()));

    // 4.7 — сессионное хранилище: %LOCALAPPDATA%/photo_explorer/sessions.
    // Один раз отсканировали папку — при повторном входе открываем мгновенно.
    let sessions_dir = dirs::data_local_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("photo_explorer")
        .join("sessions");
    let store = Arc::new(JsonSessionStore::new(sessions_dir));

    // Этап 2 — персистентное хранилище избранного:
    // %LOCALAPPDATA%/photo_explorer/favorites.json (рядом с сессиями).
    // Загружается ОДИН раз при старте; каждое изменение (toggle/prune)
    // сохраняется на диск атомарно (tmp + rename) — избранное переживает
    // перезапуск приложения. Порт FavoritesStore, реализация — адаптер
    // (Hexagonal): UI-слой знает только контракт порта.
    let favorites_store = Rc::new(crate::favorites::JsonFavoritesStore::new(
        dirs::data_local_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("photo_explorer")
            .join("favorites.json"),
    ));
    // Показываем экран «Проекты» при входе (если есть сохранённые сессии
    // или избранное — на стартовом экране есть что показать; кнопка
    // «♥ Избранное» живёт именно на нём).
    {
        let ui_weak = ui.as_weak();
        let has_any = store.summaries().map(|l| !l.is_empty()).unwrap_or(false);
        // Этап 2 — непустое избранное тоже повод показать стартовый экран.
        let has_fav = !favorites_store.favorites().is_empty();
        if has_any || has_fav {
            if let Some(w) = ui_weak.upgrade() {
                w.set_show_start(true);
            }
        }
        refresh_session_list(&store, &thumbs, &ui_weak);
    }

    // LRU-кэш полных изображений (сырой RGBA, Send) — для воркера.
    // 4.4c-4 — 40 (было 20): предзагрузка 3×2 соседей + текущие кадры
    // должны помещаться, иначе соседи вытесняют друг друга до показа.
    let viewer_cache: Arc<Mutex<ViewerCache>> =
        Arc::new(Mutex::new(ViewerCache::new(40.try_into().unwrap())));

    // 4.3d-v7 — UI-кэш ГОТОВЫХ slint::Image (ключ — путь).
    // КОРЕНЬ фикса затупа: раньше на КАЖДЫЙ кадр (даже из кэша) UI-поток строил
    // slint::Image из сырого RGBA попиксельно (до 26 МБ на фото) — при 20-30
    // событиях/сек это гигабайты копирования в главном потоке → затуп.
    // Теперь: воркер один раз строит slint::Image и кладёт сюда; показ из кэша
    // = set_viewer_image(img.clone()) — clone дешёвый (внутри Rc). Без копирования.
    // slint::Image НЕ Send → кэш в Rc<RefCell>, живёт только в UI-потоке.
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::rc::Rc;
    type ImageCache = Rc<RefCell<HashMap<std::path::PathBuf, slint::Image>>>;
    let image_cache: ImageCache = Rc::new(RefCell::new(HashMap::new()));
    const IMAGE_CACHE_MAX: usize = 40; // 4.4c-4 — под предзагрузку 3 соседей

    // Поколение загрузки: инкрементируется при каждом переключении фото.
    // Фоновый поток сверяет своё поколение перед применением результата —
    // если пользователь уже листает дальше, устаревший результат отбрасывается.
    // Это убирает «мигание» чужими фото и лавину потоков при быстром листании.
    let viewer_generation: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));

    // 4.4b — поколение ГАЛЕРЕИ: инкремент при открытии проекта/скане папки.
    // Фоновые батчи миниатюр сверяют его перед добавлением в модель — если
    // пользователь открыл другой проект, батчи старого отменяются (не будут
    // подмешиваться в чужую сетку).
    let gallery_gen: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));

    // 4.3e — направление последнего листания (+1 вперёд / −1 назад).
    // Нужно для авто-скипа битого файла: скип идём в ту же сторону, куда листал
    // пользователь. AtomicI32 — доступ из воркера и UI без блокировок.
    use std::sync::atomic::AtomicI32;
    let last_direction: Arc<AtomicI32> = Arc::new(AtomicI32::new(1));

    // 4.6c (Фаза 2) — глобальные настройки «Ультра-скорость»: галка (ВЫКЛ
    // по умолчанию — бережёт батарею) + число ядер (по умолчанию половина).
    // Воркер читает атомики при каждом декоде — смена настройки применяется
    // к СЛЕДУЮЩЕМУ кадру без перезапуска. Хранение: %LOCALAPPDATA%.
    // 0.7.0 — здесь же настройки слайдшоу (interval/order/repeat):
    // загружаются ОДИН раз, применяются к контроллеру ниже.
    let global_settings: Arc<crate::settings::GlobalSettings> = Arc::new(crate::settings::load());
    let (ultra_on, ultra_threads) = global_settings.snapshot();
    log::info!("viewer: настройки Ультра-скорости: включена={ultra_on}, потоков={ultra_threads}");

    // Максимальная сторона изображения для viewer (downscale до размера экрана).
    const VIEWER_MAX_SIZE: u32 = 2560;

    // 4.3e — автоскрытие управления viewer: кнопки гаснут через 2.5с бездействия.
    const CONTROLS_HIDE_MS: u64 = 2500;
    // 0.7.1 — сколько живёт тост слайдшоу («Нет избранных…»), мс.
    const SLIDESHOW_TOAST_MS: u64 = 2000;
    let controls_timer = std::rc::Rc::new(slint::Timer::default());
    // 0.7.0 — блокировка автоскрытия: курсор над панелью slideshow/анимации
    // или pointer pressed/dragging (тянем бегунок) — таймер не взводится.
    // Счётчик: несколько панелей могут держать hold одновременно (GIF в
    // слайдшоу), поэтому Rust-сторона агрегирует по флагу из Slint.
    let controls_hold = std::rc::Rc::new(std::cell::Cell::new(false));

    // 4.3d-v6 — ОДИН постоянный воркер-поток (вместо spawn на задачу).
    // Раньше на каждое нажатие создавался новый ОС-поток; при удержании их
    // сотни → ОС захлёбывался, память RGBA не успевала чиститься → затуп.
    // Теперь: один воркер живёт всё время, UI шлёт задачи в канал (producer-
    // consumer). Воркер дренирует очередь (берёт последнюю актуальную по gen),
    // декодирует ОДНО фото и отдаёт в UI. Всегда ровно 1 фоновый поток.
    use std::sync::mpsc;
    // 4.6a [CONC] — идентификатор задачи в логах = generation (уникален
    // на каждый переход); отдельный счётчик не нужен (KISS).
    // 4.6b (Фаза 1) — ДВА канала на тот же ОДИН поток. Логи [CONC] показали
    // корень тормоза «размытое висит ~10 сек»: тяжёлый сосед-Preload
    // (downscale 3840x2160 — 5.5 с) вставал в общей FIFO-очереди ПЕРЕД
    // текущим кадром. Теперь priority несёт ТОЛЬКО Photo (текущий кадр),
    // bg — только Preload (соседи); воркер опустошает priority первым и
    // лишь при пустом берёт ОДНУ bg-задачу (см. recv_priority_aware).
    enum LoadTask {
        Photo {
            index: i32,
            path: std::path::PathBuf,
            generation: u64,
            // 4.3e — глубина авто-скипа битых файлов (0 = обычный показ).
            // Защита от зацикливания: если превысила размер списка — стоп + плашка.
            skip_depth: u32,
        },
        Preload {
            path: std::path::PathBuf,
        },
    }
    let (priority_tx, priority_rx) = mpsc::channel::<LoadTask>();
    let (bg_tx, bg_rx) = mpsc::channel::<LoadTask>();
    // ui_weak для воркера (Send): Weak<GalleryScreen> — Send.
    let ui_weak_for_viewer = ui.as_weak();
    // Воркер-поток: цикл приёма задач. Send-данные (Vec<u8>) отдаём в UI
    // через invoke_from_event_loop (slint::Image — не Send, строим в UI-потоке).
    {
        let viewer_cache = viewer_cache.clone();
        let viewer_generation = viewer_generation.clone();
        let last_direction = last_direction.clone();
        let global_settings = global_settings.clone();
        let ui_weak_for_viewer = ui_weak_for_viewer.clone();
        std::thread::spawn(move || {
            log::info!("viewer worker: запущен (1 поток, каналы priority/bg)");
            let viewer_cache = viewer_cache;
            let viewer_generation = viewer_generation;
            let last_direction = last_direction;
            let global_settings = global_settings;
            // 4.6b — пауза, когда ОБА канала пусты: не жжём CPU холостым
            // опросом; фоновая задача при простое ждёт максимум это время.
            let idle_poll = std::time::Duration::from_millis(100);
            while let Some(task) = recv_priority_aware(&priority_rx, &bg_rx, idle_poll) {
                match task {
                    LoadTask::Photo {
                        index,
                        path,
                        generation: my_gen,
                        skip_depth,
                    } => {
                        // Дренируем очередь: если в канале ещё есть задачи —
                        // берём последнюю (промежуточные пропускаем, не декодируя).
                        // 4.6a [CONC] — drain_to_last возвращает также СКОЛЬКО
                        // задач было пропущено (глубина очереди на момент приёма).
                        let (index, path, my_gen, skip_depth, skipped) =
                            drain_to_last(&priority_rx, index, path, my_gen, skip_depth);
                        log::debug!(
                            "[CONC] worker: Photo idx={index} gen={my_gen} depth={skip_depth} skipped={skipped}"
                        );
                        // Устаревшая задача — пропускаем (пользователь ушёл дальше).
                        if viewer_generation.load(Ordering::SeqCst) != my_gen {
                            log::debug!("[CONC] worker: устарела gen={my_gen}, пропускаю");
                            continue;
                        }
                        let decode_start = std::time::Instant::now();
                        let result = load_full_image(path, viewer_cache.clone(), &global_settings);
                        log::debug!(
                            "[CONC] worker: Photo idx={index} декод за {} мс ({})",
                            decode_start.elapsed().as_millis(),
                            resize_mode_label(&global_settings)
                        );
                        let gen = viewer_generation.clone();
                        let dir = last_direction.load(Ordering::SeqCst);
                        let ui_weak = ui_weak_for_viewer.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            // Устарел к моменту готовности — не показываем.
                            let cur = gen.load(Ordering::SeqCst);
                            if cur != my_gen {
                                log::debug!("worker: результат устарел my={my_gen} cur={cur}");
                                return;
                            }
                            if let Some(w) = ui_weak.upgrade() {
                                // 4.4c-4 — двойная защита: результат применяется
                                // к экрану ТОЛЬКО если текущий viewer-index всё
                                // ещё равен индексу задачи (поколение уже
                                // сверено выше). Устраняет «чёткое само
                                // меняется на иное» при гонках предзагрузки.
                                if w.get_viewer_index() != index {
                                    log::debug!(
                                        "worker: индекс ушёл (задача={index}, текущий={}) — не показываем",
                                        w.get_viewer_index()
                                    );
                                    return;
                                }
                                match result {
                                    Ok((data, w_px, h_px)) => {
                                        let mut buf =
                                            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(
                                                w_px, h_px,
                                            );
                                        let pixels = buf.make_mut_slice();
                                        for (dst, chunk) in
                                            pixels.iter_mut().zip(data.as_chunks::<4>().0)
                                        {
                                            dst.r = chunk[0];
                                            dst.g = chunk[1];
                                            dst.b = chunk[2];
                                            dst.a = chunk[3];
                                        }
                                        // 4.3g — размеры картинки для клампа «край в край».
                                        w.set_viewer_img_w(w_px as f32);
                                        w.set_viewer_img_h(h_px as f32);
                                        w.set_viewer_image(slint::Image::from_rgba8(buf));
                                        // 4.3e — успешный показ: гасим плашку ошибки.
                                        w.set_viewer_error("".into());
                                        log::debug!("[CONC] put: worker idx={index} gen={my_gen}");
                                    }
                                    Err(e) => {
                                        // 4.3e — авто-скип битого файла: просим UI
                                        // показать следующий кадр в текущем направлении.
                                        // UI-колбэк request-skip сам решает границы и
                                        // защиту от зацикливания (ему доступен Rc-кэш).
                                        // 4.3h — передаём my_gen: если пользователь уже
                                        // ушёл дальше, скип будет проигнорирован.
                                        log::error!("worker: битый файл index={index}: {e}");
                                        let next = index + dir;
                                        let next_depth = skip_depth.saturating_add(1);
                                        w.invoke_request_skip(
                                            next,
                                            dir,
                                            next_depth as i32,
                                            my_gen as i32,
                                        );
                                    }
                                }
                            }
                        });
                    }
                    LoadTask::Preload { path } => {
                        // Предзагрузка соседа: если уже в кэше — пропускаем.
                        if lock_or_recover(&viewer_cache).contains(&path) {
                            continue;
                        }
                        // 4.6a [CONC] — фон: тайминг декода соседа (мешал ли
                        // он текущему кадру — видно в логе). Путь логируем ДО
                        // перемещения в load_full_image.
                        let shown = path.display().to_string();
                        let t0 = std::time::Instant::now();
                        let _ = load_full_image(path, viewer_cache.clone(), &global_settings);
                        log::debug!(
                            "[CONC] worker: Preload «{shown}» за {} мс ({})",
                            t0.elapsed().as_millis(),
                            resize_mode_label(&global_settings)
                        );
                    }
                }
            }
            log::info!("viewer worker: завершён");
        });
    }
    // 4.6b (Фаза 1) — приём задачи с ПРИОРИТЕТОМ текущего кадра:
    // 1) пока в priority есть задачи — читаем только его (Photo всегда
    //    впереди соседей: тяжёлый Preload больше не встаёт в очередь перед
    //    кадром, который пользователь смотрит прямо сейчас);
    // 2) priority пуст — ОДНА задача из bg (между соседями снова проверяем
    //    priority — нажатие пользователя всегда побеждает);
    // 3) оба пусты — блокируемся на priority с таймаутом idle_poll
    //    (холостого опроса нет, CPU не жжём).
    // None = priority-канал закрыт (UI ушёл) — воркер завершается. bg-канал
    // живёт и закрывается вместе с priority (оба tx лежат в ViewerCtx).
    fn recv_priority_aware(
        priority_rx: &mpsc::Receiver<LoadTask>,
        bg_rx: &mpsc::Receiver<LoadTask>,
        idle_poll: std::time::Duration,
    ) -> Option<LoadTask> {
        loop {
            match priority_rx.try_recv() {
                Ok(task) => return Some(task),
                Err(mpsc::TryRecvError::Disconnected) => return None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            // Фон пуст или отключён — не страшно: живём, пока жив priority.
            if let Ok(task) = bg_rx.try_recv() {
                return Some(task);
            }
            match priority_rx.recv_timeout(idle_poll) {
                Ok(task) => return Some(task),
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
    // Дренирование: берём последнюю задачу Photo из канала, пропуская промежуточные.
    // 4.6a [CONC] — возвращает также сколько задач было пропущено (видимость
    // глубины очереди в логах).
    fn drain_to_last(
        rx: &mpsc::Receiver<LoadTask>,
        mut index: i32,
        mut path: std::path::PathBuf,
        mut generation: u64,
        mut skip_depth: u32,
    ) -> (i32, std::path::PathBuf, u64, u32, usize) {
        let mut skipped = 0usize;
        while let Ok(next) = rx.try_recv() {
            skipped += 1;
            if let LoadTask::Photo {
                index: i,
                path: p,
                generation: g,
                skip_depth: d,
            } = next
            {
                index = i;
                path = p;
                generation = g;
                skip_depth = d;
            }
            // Preload-задачи игнорируем при дренировании (они низкого приоритета).
        }
        (index, path, generation, skip_depth, skipped)
    }

    /// 4.3i — контекст вьюера: всё состояние показа фото в одном месте
    /// (KISS/DRY): список фото, кэши, поколение, направление, канал воркеру.
    /// ЕДИНЫЙ переход switch_to_photo: одно поколение на переход делят
    /// миниатюра (мгновенно) и чёткое фото — обе записи идут в ОДИН слой
    /// viewer-image и сверяются с одним поколением, поэтому два разных
    /// кадра физически не могут показаться одновременно.
    struct ViewerCtx {
        photos: Arc<Mutex<Vec<Photo>>>,
        ui_weak: slint::Weak<GalleryScreen>,
        cache: Arc<Mutex<ViewerCache>>,
        image_cache: ImageCache,
        generation: Arc<AtomicU64>,
        last_direction: Arc<AtomicI32>,
        /// 4.6b — приоритетный канал: ТОЛЬКО текущий кадр (Photo). Воркер
        /// опустошает его первым — сосед больше не встаёт перед кадром,
        /// который пользователь смотрит прямо сейчас.
        priority_tx: mpsc::Sender<LoadTask>,
        /// 4.6b — фоновый канал: предзагрузка соседей (без приоритета).
        bg_tx: mpsc::Sender<LoadTask>,
        /// 4.4a — режим листания текущего проекта (edge/cycle/random).
        /// Меняется при открытии сессии и из панели ⚙; UI-поток — RefCell ок.
        nav_mode: Rc<RefCell<NavMode>>,
        /// 4.4c — перемешанный порядок индексов для random-режима.
        /// Строится ОДИН раз при включении random (биекция 0..count);
        /// None в edge/cycle. Порядок фиксирован → «назад» честно
        /// возвращает предыдущее просмотренное фото.
        shuffle_order: RefCell<Option<Vec<i32>>>,
        /// 4.4c — текущая ПОЗИЦИЯ в перемешанном списке (не индекс фото!).
        shuffle_pos: Cell<i32>,
        /// 4.7a-fix2 — глобальные настройки (нужны переходу для анимации:
        /// галка «зациклить» читается аниматором на каждом проходе).
        settings: Arc<crate::settings::GlobalSettings>,
        /// 4.4c-3 — индексы битых файлов (воркер помечает при ошибке декода).
        /// Навигация всех режимов их ПРОПУСКАЕТ: random больше не попадает в
        /// битые серии (миниатюра битого не мелькает, скип не уводит на другой
        /// кадр). UI-поток — RefCell ок; растёт по ходу просмотра.
        broken: Rc<RefCell<std::collections::HashSet<i32>>>,
        /// 4.7j — индексы, СКРЫТЫЕ фильтром расширений: навигация листает
        /// ТОЛЬКО по видимым (отфильтровал видео → стрелки ходят строго
        /// по видео). Пересобирается при смене галочек фильтра.
        filtered_out: RefCell<std::collections::HashSet<i32>>,
        /// 4.7a-fix2 — (index, generation) ТЕКУЩЕЙ играющей анимации.
        /// Аниматор — ЕДИНСТВЕННЫЙ писатель viewer-image, пока играет:
        /// статичные ветки (миниатюра, кэш Photo из request_load) для ЭТОГО
        /// перехода слой не трогают — иначе кэш перетирает играющие кадры
        /// первым статичным («GIF замер»). Arc<Mutex> — флаг живёт в
        /// потоке-аниматоре (Send), читают статичные писатели (UI-поток).
        anim_playing: Arc<Mutex<Option<(i32, u64)>>>,
        /// 4.7c — LRU-кэш декодированных кадров (по пути, ≤400 МБ):
        /// повторное открытие GIF — мгновенно, без повторного декода
        /// сотен кадров. Arc<Mutex> — доступ из потока-декодера (Send).
        anim_cache: Arc<Mutex<AnimFramesCache>>,
        /// 4.7d — состояние проигрывания (мост UI ⇄ аниматор): пауза,
        /// скорость, перемотка. Атомики — без блокировок, Send.
        playback: Arc<AnimPlayback>,
        /// Этап 1 — контроллер слайдшоу (очередь/порядок/повтор/блокировки).
        /// Rc<RefCell>: живёт в UI-потоке, как nav_mode.
        slideshow: Rc<RefCell<Slideshow>>,
        /// Этап 1 — таймер автоперехода слайдшоу (интервал 2..100 сек).
        /// Перезапускается на каждом переходе (slideshow_sync_timer).
        slideshow_timer: slint::Timer,
        /// 0.7.1 — таймер тоста слайдшоу (SingleShot 2 сек): очищает текст
        /// свойства slideshow-toast (см. `slideshow_show_toast`).
        slideshow_toast_timer: slint::Timer,
        /// Этап 2 — персистентное хранилище избранного (JSON в AppData):
        /// контракт порта FavoritesStore, реализация — JsonFavoritesStore.
        /// UI-поток — единственный писатель, RefCell внутри ок.
        favorites: Rc<crate::favorites::JsonFavoritesStore>,
        /// Этап 1 — слабая ссылка контекста на себя: таймеру нужен
        /// доступ к контексту из колбэка, а Rc-цикл (ctx → таймер →
        /// колбэк → ctx) не должен держать контекст вечно. Заполняется
        /// ОДИН раз сразу после создания viewer_ctx (см. ниже).
        self_weak: RefCell<Option<std::rc::Weak<ViewerCtx>>>,
    }

    impl ViewerCtx {
        /// 4.7j — набор индексов, которые навигация ПРОПУСКАЕТ:
        /// битые ∪ скрытые фильтром. Единая точка для всех режимов
        /// листания (DRY): nav_next/nav_random_next получают его как
        /// «skip set» — механика пропуска уже умеет обходить такие.
        fn skip_set(&self) -> std::collections::HashSet<i32> {
            let mut s = self.broken.borrow().clone();
            s.extend(self.filtered_out.borrow().iter().copied());
            s
        }

        /// 4.4c — сменить режим листания. При включении random строит
        /// перемешанный список (один раз — порядок фиксируется, «назад»
        /// честный); при выключении — сбрасывает. Из on_open_session и ⚙.
        fn set_nav(&self, mode: NavMode) {
            *self.nav_mode.borrow_mut() = mode;
            match mode {
                NavMode::Random => {
                    let count = lock_or_recover(&self.photos).len() as i32;
                    let order = shuffled_order(count);
                    // Текущее фото — стартовая позиция, если оно в списке.
                    let cur = self
                        .ui_weak
                        .upgrade()
                        .map(|w| w.get_viewer_index())
                        .unwrap_or(0);
                    let start = order.iter().position(|&i| i == cur).unwrap_or(0) as i32;
                    *self.shuffle_order.borrow_mut() = Some(order);
                    self.shuffle_pos.set(start);
                }
                NavMode::Edge | NavMode::Cycle => {
                    *self.shuffle_order.borrow_mut() = None;
                    self.shuffle_pos.set(0);
                }
            }
        }

        /// 4.7a-fix2 — играет ли анимация для ЭТОГО перехода (index+gen)?
        /// Пока аниматор владеет слоем, статичные писатели (миниатюра,
        /// кэш-ветки request_load) для этого перехода слой не трогают —
        /// иначе кэш перетирает играющие кадры первым статичным кадром.
        fn anim_owns_layer(&self, index: i32, my_gen: u64) -> bool {
            matches!(
                *lock_or_recover(&self.anim_playing),
                Some((i, g)) if i == index && g == my_gen
            )
        }

        /// ЕДИНЫЙ переход к фото (4.3i): инкрементирует поколение, мгновенно
        /// пишет миниатюру в единый viewer-image и запрашивает чёткое фото
        /// ТОЙ ЖЕ генерацией. Открытие, next/prev и скип используют только
        /// эту схему — она существует в одном месте (DRY), и все записи в
        /// слой сверяются с одним поколением.
        /// 4.4c-3 — show_thumb=false для кандидата скипа: не показываем
        /// миниатюру, пока не знаем, что файл годный (иначе миниатюра битого
        /// мелькала перед уходом на другой кадр).
        fn switch_to_photo(&self, index: i32, skip_depth: u32, show_thumb: bool) {
            let my_gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
            // 4.7d-fix2 — панель анимации прячется СРАЗУ на новом переходе:
            // раньше anim-active висел true от прошлого GIF и панель
            // оставалась на статичных фото. Аниматор включит её обратно,
            // только если реально запустится (кадров > 1).
            if let Some(w) = self.ui_weak.upgrade() {
                w.set_anim_active(false);
                // 4.7b-2-fix — сброс режима видео на новом переходе:
                // панель следующей анимации начнёт с чистой подписи.
                w.set_anim_is_video(false);
            }
            if show_thumb {
                self.show_thumbnail(index, my_gen);
            }
            // 4.7g — видео НЕ отправляем воркеру как «фото»: image::open
            // не умеет mp4 → Err → файл попадал в «битые» → авто-скип
            // перелистывал видео сразу после открытия. Кадр видео
            // показывает видео-ветка ниже (first_frame_rgba/заглушка).
            let is_video = {
                let p = lock_or_recover(&self.photos);
                p.get(index.max(0) as usize)
                    .map(|ph| crate::media::is_video(&ph.path))
                    .unwrap_or(false)
            };
            if !is_video {
                self.request_load(index, my_gen, skip_depth);
            }
            // 4.7a-fix2 — анимация — ответственность ПЕРЕХОДА, а не воркера:
            // раньше decode кадров жил в воркере, и при повторном открытии
            // GIF из кэша (кэш-хит минует воркер) аниматор НЕ запускался —
            // «GIF замер на статике». Теперь: если файл потенциально
            // анимированный (по расширению), спавним поток-декодер кадров;
            // он сам решит (0-1 кадр = статика = ничего) и запустит
            // аниматор. Поколение сверяется на каждом шаге — листание
            // убивает поток мгновенно.
            let path_opt = {
                let p = lock_or_recover(&self.photos);
                p.get(index as usize).map(|ph| ph.path.clone())
            };
            if let Some(path) = path_opt {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
                    .unwrap_or_default();
                // 4.7b-2 — ВИДЕО: ПОТОКОВОЕ проигрывание (без звука —
                // звук 4.7b-3). VideoStream держит ридер MF в ЭТОМ потоке,
                // кадры идут по одному (не гигабайты в памяти). Пауза между
                // кадрами — по таймингу сэмпла (time_100ns), управление —
                // та же панель 4.7d, что у GIF (AnimPlayback: пауза/
                // скорость/зацикливание). Листание рвёт поток (поколение).
                if matches!(ext.as_str(), "mp4" | "webm" | "mov" | "mkv" | "avi") {
                    let gen = self.generation.clone();
                    let ui_weak = self.ui_weak.clone();
                    let anim_playing = self.anim_playing.clone();
                    let playback = self.playback.clone();
                    let settings = self.settings.clone();
                    let idx = index;
                    let video_path = path.clone();
                    std::thread::spawn(move || {
                        if gen.load(Ordering::SeqCst) != my_gen {
                            return;
                        }
                        match crate::media::VideoStream::open(&video_path) {
                            Ok(mut stream) => {
                                let (w, h) = stream.size();
                                // 4.7j — длительность МГНОВЕННАЯ (метаданные
                                // контейнера MF_PD_DURATION, читается в open):
                                // шкала «0:00 / полная длина» с первого кадра,
                                // как в плеерах. Прежний путь (прогон кадров +
                                // .dur-кэш + параллельный поток) УДАЛЁН.
                                let duration_ms = (stream.duration_100ns() / 10_000).max(1) as i32;
                                log::info!(
                                    "video: поток открыт {w}x{h}, длительность {duration_ms} мс"
                                );
                                // Панель 4.7d: включаем; бегунок = позиция
                                // в видео (мс), максимум = длительность.
                                let ap = anim_playing.clone();
                                let ui_weak_start = ui_weak.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    *lock_or_recover(&ap) = Some((idx, my_gen));
                                    if let Some(w_ui) = ui_weak_start.upgrade() {
                                        w_ui.set_anim_active(true);
                                        // 4.7b-2-fix — режим ВИДЕО: шкала
                                        // в секундах, флаг включён.
                                        w_ui.set_anim_is_video(true);
                                        w_ui.set_anim_total(duration_ms.max(1));
                                        w_ui.set_anim_frame(0);
                                        w_ui.set_anim_paused(false);
                                    }
                                });
                                playback.set_total(duration_ms.max(1) as usize);
                                playback.set_frame(0);
                                playback.set_paused(false);
                                // Начало воспроизведения (для пауз между кадрами).
                                let mut started = std::time::Instant::now();
                                // 4.7b-4 — показ кадра в UI (DRY: обычный показ и
                                // freeze-frame перемотки на паузе — один путь).
                                let show_frame = {
                                    let gen = gen.clone();
                                    let ui_weak = ui_weak.clone();
                                    let playback = playback.clone();
                                    move |f: crate::media::VideoFrame| {
                                        let pos_ms = (f.time_100ns / 10_000).max(0) as i32;
                                        let (data, fw, fh) = (f.data, f.w, f.h);
                                        let gen_f = gen.clone();
                                        let ui_weak_frame = ui_weak.clone();
                                        let _ = slint::invoke_from_event_loop(move || {
                                            if gen_f.load(Ordering::SeqCst) != my_gen {
                                                return;
                                            }
                                            if let Some(w_ui) = ui_weak_frame.upgrade() {
                                                if w_ui.get_viewer_index() != idx {
                                                    return;
                                                }
                                                let mut buf = slint::SharedPixelBuffer::<
                                                    slint::Rgba8Pixel,
                                                >::new(
                                                    fw, fh
                                                );
                                                let pixels = buf.make_mut_slice();
                                                for (dst, chunk) in
                                                    pixels.iter_mut().zip(data.as_chunks::<4>().0)
                                                {
                                                    dst.r = chunk[0];
                                                    dst.g = chunk[1];
                                                    dst.b = chunk[2];
                                                    dst.a = chunk[3];
                                                }
                                                w_ui.set_viewer_img_w(fw as f32);
                                                w_ui.set_viewer_img_h(fh as f32);
                                                w_ui.set_viewer_image(slint::Image::from_rgba8(
                                                    buf,
                                                ));
                                                // Бегунок = позиция в видео (мс).
                                                w_ui.set_anim_frame(pos_ms);
                                            }
                                        });
                                        playback.set_frame(pos_ms.max(0) as usize);
                                    }
                                };
                                // 4.7b-4 — цель активной перемотки (100-нс): MF
                                // встаёт на keyframe ≤ цели, кадры ДО цели
                                // проматываются без показа, кадр на цели —
                                // немедленно. None = перемотки нет.
                                let mut seek_target_100ns: Option<i64> = None;
                                // 4.7b-4 — предохранитель frame-drop: если декод
                                // СТАБИЛЬНО медленнее реального времени, безлимитный
                                // пропуск не показал бы вообще ничего. После
                                // MAX_DROPS пропущенных подряд — показ принудительно
                                // + пересинхронизация часов (видео чуть дёргано,
                                // но идёт в реальном времени, не «слоумоушен»).
                                const MAX_DROPS: u32 = 15;
                                let mut dropped_in_a_row: u32 = 0;
                                // 4.7b-5 — замер производительности (INFO раз в
                                // секунду): сколько кадров ПОКАЗАНО и средний декод.
                                // Видно по логу, тянет ли DXVA реальный fps.
                                let mut fps_window_start = std::time::Instant::now();
                                let mut fps_shown: u32 = 0;
                                let mut fps_decode_sum_ms: u64 = 0;
                                // 4.7b-5-fix — ТРОТТЛИНГ доставки в UI: не слать
                                // кадры чаще 30/сек (33 мс). Декод мелких видео
                                // давал 50–58 кадр/сек — UI-поток захлёбывался
                                // (буфер + текстура + перерисовка сцены на КАЖДЫЙ
                                // кадр), отсюда «рывки» даже при быстром декоде.
                                // 30 fps — потолок для видео; лишние кадры
                                // декодируются, но не гонятся в UI.
                                const UI_FRAME_INTERVAL: std::time::Duration =
                                    std::time::Duration::from_millis(33);
                                let mut last_ui_frame =
                                    std::time::Instant::now() - UI_FRAME_INTERVAL; // первый кадр — сразу
                                'video: loop {
                                    // Поколение сменилось — ушли с видео, стоп.
                                    if gen.load(Ordering::SeqCst) != my_gen {
                                        break 'video;
                                    }
                                    // 4.7b-4 — ПЕРЕМОТКА: бегунок прислал позицию
                                    // (мс) — SetCurrentPosition прыгает к ближайшему
                                    // ключевому кадру мгновенно, в ЛЮБУЮ сторону
                                    // (прежде промотка вперёд декодировала все
                                    // промежуточные кадры — секунды заморозки,
                                    // назад не работало вовсе). Отсчёт времени
                                    // сдвигаем на позицию прыжка.
                                    if let Some(seek_ms) = playback.take_seek() {
                                        let target_100ns = i64::from(seek_ms).max(0) * 10_000;
                                        if stream.seek_100ns(target_100ns).is_ok() {
                                            started = std::time::Instant::now()
                                                - std::time::Duration::from_nanos(
                                                    (target_100ns as u64) * 100,
                                                );
                                            seek_target_100ns = Some(target_100ns);
                                            dropped_in_a_row = 0;
                                        }
                                    }
                                    // Пауза (панель): крутимся на месте, кадр
                                    // держится, время НЕ течёт (started сдвигаем).
                                    if playback.is_paused() {
                                        // 4.7b-4 — перемотка НА ПАУЗЕ: прыжок сделан
                                        // выше (seek проверяется до паузы). Декодируем
                                        // ДО ТОЧНОЙ ЦЕЛИ (кадры между keyframe и
                                        // целью — мимо) и показываем freeze-frame
                                        // на новой позиции, как в нормальных плеерах.
                                        if let Some(target) = seek_target_100ns.take() {
                                            loop {
                                                match stream.next_frame() {
                                                    Ok(Some(f)) if f.time_100ns < target => {
                                                        continue; // до цели — мимо
                                                    }
                                                    Ok(Some(f)) => {
                                                        show_frame(f);
                                                        break;
                                                    }
                                                    _ => break, // конец/ошибка — стоим
                                                }
                                            }
                                            continue;
                                        }
                                        std::thread::sleep(std::time::Duration::from_millis(30));
                                        started += std::time::Duration::from_millis(30);
                                        continue;
                                    }
                                    let frame = match stream.next_frame() {
                                        Ok(Some(f)) => f,
                                        Ok(None) => {
                                            // Конец видео: зацикливание —
                                            // переоткрываем ридер; иначе стоп.
                                            if settings.loop_animation_on() {
                                                match crate::media::VideoStream::open(&video_path) {
                                                    Ok(s) => {
                                                        // Этап 1 — loop: слайдшоу
                                                        // блокирует автопереход.
                                                        let ui_weak_hold = ui_weak.clone();
                                                        let _ = slint::invoke_from_event_loop(
                                                            move || {
                                                                if let Some(w) =
                                                                    ui_weak_hold.upgrade()
                                                                {
                                                                    w.invoke_slideshow_anim_event(
                                                                        idx,
                                                                        AnimEvent::Hold.code(),
                                                                    );
                                                                }
                                                            },
                                                        );
                                                        stream = s;
                                                        started = std::time::Instant::now();
                                                        playback.set_frame(0);
                                                        // 4.7b-4 — рестарт с нуля:
                                                        // хвостовая перемотка и счётчик
                                                        // пропусков больше не актуальны.
                                                        seek_target_100ns = None;
                                                        dropped_in_a_row = 0;
                                                        continue 'video;
                                                    }
                                                    Err(_) => break 'video,
                                                }
                                            }
                                            // Этап 1 — конец без loop: сообщить
                                            // слайдшоу (переход к следующему).
                                            {
                                                let ui_weak_fin = ui_weak.clone();
                                                let _ = slint::invoke_from_event_loop(move || {
                                                    if let Some(w) = ui_weak_fin.upgrade() {
                                                        w.invoke_slideshow_anim_event(
                                                            idx,
                                                            AnimEvent::Finished.code(),
                                                        );
                                                    }
                                                });
                                            }
                                            break 'video;
                                        }
                                        Err(e) => {
                                            log::warn!("video: {e}");
                                            break 'video;
                                        }
                                    };
                                    // 4.7b-4 — ТАЙМИНГ + FRAME-DROP:
                                    // • кадры ДО цели перемотки — мимо, без сна
                                    //   (MF встал на keyframe ≤ цели — добегаем до
                                    //   точной позиции мгновенно, без показа);
                                    // • кадр на цели — показ НЕМЕДЛЕННО, часы
                                    //   ставятся на этот кадр (иначе при скорости
                                    //   ≠ 1× ждали бы его «due»);
                                    // • просроченный кадр (due в прошлом — декод
                                    //   отстал) — пропуск: видео идёт в реальном
                                    //   времени, а не «слоумоушеном»;
                                    // • предохранитель MAX_DROPS: декод стабильно
                                    //   медленнее → принудительный показ +
                                    //   пересинхронизация часов на этот кадр.
                                    let speed = playback.speed_tenths();
                                    let frame_offset = std::time::Duration::from_nanos(
                                        (frame.time_100ns.max(0) as u64) * 100 * 10
                                            / u64::from(speed),
                                    );
                                    let now = std::time::Instant::now();
                                    if let Some(target) = seek_target_100ns {
                                        if frame.time_100ns < target {
                                            continue; // до цели перемотки — мимо
                                        }
                                        seek_target_100ns = None; // цель достигнута
                                        dropped_in_a_row = 0;
                                        started = now - frame_offset;
                                    } else if started + frame_offset < now {
                                        if dropped_in_a_row < MAX_DROPS {
                                            dropped_in_a_row += 1;
                                            continue; // просрочен — пропускаем
                                        }
                                        started = now - frame_offset; // пересинхронизация
                                        dropped_in_a_row = 0;
                                    }
                                    let due = started + frame_offset;
                                    if due > now {
                                        std::thread::sleep(due - now);
                                    }
                                    // 4.7b-5-fix — троттлинг: кадр не чаще 30/сек.
                                    // Кадр, пришедший раньше интервала, НЕ
                                    // отправляется в UI (skip) — следующий due
                                    // тайминга всё равно приведёт нужный кадр.
                                    if last_ui_frame.elapsed() < UI_FRAME_INTERVAL {
                                        continue;
                                    }
                                    last_ui_frame = std::time::Instant::now();
                                    // 4.7b-5 — статистика показа (до show_frame,
                                    // чтобы замер не влиял на тайминг).
                                    fps_shown += 1;
                                    fps_decode_sum_ms += u64::from(frame.decode_ms);
                                    let fps_elapsed = fps_window_start.elapsed();
                                    if fps_elapsed >= std::time::Duration::from_secs(1) {
                                        log::info!(
                                            "video: {} кадр/сек, декод ~{} мс/кадр",
                                            fps_shown,
                                            if fps_shown > 0 {
                                                fps_decode_sum_ms / u64::from(fps_shown)
                                            } else {
                                                0
                                            }
                                        );
                                        fps_window_start = std::time::Instant::now();
                                        fps_shown = 0;
                                        fps_decode_sum_ms = 0;
                                    }
                                    show_frame(frame);
                                }
                                // Освобождаем слой анимации при выходе.
                                {
                                    let ap = anim_playing.clone();
                                    let _ = slint::invoke_from_event_loop(move || {
                                        let mut g = lock_or_recover(&ap);
                                        if *g == Some((idx, my_gen)) {
                                            *g = None;
                                        }
                                    });
                                }
                            }
                            Err(e) => {
                                log::warn!("video: {e}");
                                // Провал открытия — заглушка (как 4.7f).
                                let (data, w, h) = crate::media::video_placeholder();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if gen.load(Ordering::SeqCst) != my_gen {
                                        return;
                                    }
                                    if let Some(w_ui) = ui_weak.upgrade() {
                                        if w_ui.get_viewer_index() != idx {
                                            return;
                                        }
                                        // Этап 1 — видео не открылось: аниматора
                                        // не будет — сообщить слайдшоу Static,
                                        // иначе anim_wait зависнет.
                                        w_ui.invoke_slideshow_anim_event(
                                            idx,
                                            AnimEvent::Static.code(),
                                        );
                                        let mut buf =
                                            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(
                                                w, h,
                                            );
                                        let pixels = buf.make_mut_slice();
                                        for (dst, chunk) in
                                            pixels.iter_mut().zip(data.as_chunks::<4>().0)
                                        {
                                            dst.r = chunk[0];
                                            dst.g = chunk[1];
                                            dst.b = chunk[2];
                                            dst.a = chunk[3];
                                        }
                                        w_ui.set_viewer_img_w(w as f32);
                                        w_ui.set_viewer_img_h(h as f32);
                                        w_ui.set_viewer_image(slint::Image::from_rgba8(buf));
                                    }
                                });
                            }
                        }
                    });
                }
                if matches!(ext.as_str(), "gif" | "png" | "apng" | "webp") {
                    let gen = self.generation.clone();
                    let ui_weak = self.ui_weak.clone();
                    let settings = self.settings.clone();
                    let anim_playing = self.anim_playing.clone();
                    let anim_cache = self.anim_cache.clone();
                    let playback = self.playback.clone();
                    let idx = index;
                    std::thread::spawn(move || {
                        // Поколение уже ушло — не декодируем зря.
                        if gen.load(Ordering::SeqCst) != my_gen {
                            return;
                        }
                        // 4.7c — сначала КЭШ: повторное открытие того же GIF
                        // стартует аниматор мгновенно, без декода сотен
                        // кадров. Клоны кадров из кэша — аниматор владеет
                        // своей копией (кэш не отдаёт ссылки наружу).
                        let cached = lock_or_recover(&anim_cache).get(&path);
                        let frames = match cached {
                            Some(frames) => {
                                log::debug!(
                                    "[ANIM] кэш кадров: ХИТ «{}» ({} кадров)",
                                    path.display(),
                                    frames.len()
                                );
                                frames
                            }
                            None => {
                                log::debug!(
                                    "[ANIM] кэш кадров: МИМО — декодирую «{}»",
                                    path.display()
                                );
                                match decode_animated_frames(&path) {
                                    Ok(frames) if !frames.is_empty() => {
                                        lock_or_recover(&anim_cache).put(path, frames.clone());
                                        frames
                                    }
                                    // Статика (кадров ≤ 1) или ошибка декода:
                                    // аниматора не будет — Этап 1: сообщить
                                    // слайдшоу Static, иначе anim_wait зависнет.
                                    res => {
                                        if let Err(e) = res {
                                            log::debug!("анимация: кадры не декодировались: {e}");
                                        }
                                        let ui_weak_static = ui_weak.clone();
                                        let _ = slint::invoke_from_event_loop(move || {
                                            if let Some(w) = ui_weak_static.upgrade() {
                                                w.invoke_slideshow_anim_event(
                                                    idx,
                                                    AnimEvent::Static.code(),
                                                );
                                            }
                                        });
                                        return;
                                    }
                                }
                            }
                        };
                        spawn_animator(
                            frames,
                            idx,
                            my_gen,
                            gen,
                            ui_weak,
                            settings,
                            anim_playing,
                            playback,
                        );
                    });
                }
            }
        }

        /// Мгновенно показывает миниатюру фото по индексу (моргание).
        /// 4.3i — единый слой: миниатюра пишется в viewer-image (второго слоя
        /// больше нет). Как любая запись в слой, сверяет поколение: устаревший
        /// вызов не перезапишет кадр более нового перехода.
        /// 4.4c-6 — миниатюра ищется по ПУТИ файла (photos[index].path) —
        /// ТОМУ ЖЕ ключу, по которому request_load грузит чёткое. Раньше брали
        /// thumbnails.row_data(index): модель галереи и photos — ДВА списка,
        /// которые расходятся при досскане/догрузке батчей → index указывал
        /// на РАЗНЫЕ фото («миниатюра одна, чёткое другое»). По пути —
        /// миниатюра и чёткое гарантированно одного файла.
        fn show_thumbnail(&self, index: i32, my_gen: u64) {
            use slint::Model; // trait Model::row_data
            if self.generation.load(Ordering::SeqCst) != my_gen {
                return; // переход неактуален — слой принадлежит новому поколению
            }
            // 4.7a-fix2 — аниматор владеет слоем этого перехода: не трогаем
            // (иначе миниатюра перетрёт играющий кадр GIF).
            if self.anim_owns_layer(index, my_gen) {
                return;
            }
            // 4.4c-3 — битые не показываем: их миниатюра «врёт» (файл не
            // декодируется), а скип сейчас уведёт на другой кадр.
            if self.broken.borrow().contains(&index) {
                return;
            }
            // Истина — путь из photos (его же грузит чёткое).
            let path = {
                let p = lock_or_recover(&self.photos);
                match p.get(index as usize) {
                    Some(ph) => ph.path.to_string_lossy().to_string(),
                    None => return, // индекс вне списка — нечего показывать
                }
            };
            if let Some(w) = self.ui_weak.upgrade() {
                let thumbs = w.get_thumbnails();
                // Ищем миниатюру по ПУТИ, не по индексу модели.
                let found = (0..thumbs.row_count())
                    .filter_map(|i| thumbs.row_data(i))
                    .find(|item| item.source_path == path.as_str());
                match found {
                    Some(item) => {
                        // Размеры для клампа зума: у миниатюры то же соотношение
                        // сторон, что у полного фото, поэтому contain-fit считается
                        // корректно ещё до прихода чёткого кадра (DPI сокращается).
                        let sz = item.image.size();
                        w.set_viewer_img_w(sz.width as f32);
                        w.set_viewer_img_h(sz.height as f32);
                        w.set_viewer_image(item.image);
                        log::debug!("[CONC] show: thumb idx={index} (по пути, gen={my_gen})");
                    }
                    // Миниатюры по пути нет (батч не дошёл) — чистим слой,
                    // чтобы не показывать кадр предыдущего перехода.
                    None => {
                        w.set_viewer_image(slint::Image::default());
                        log::debug!(
                            "[CONC] show: thumb idx={index} НЕТ в модели — слой очищен (gen={my_gen})"
                        );
                    }
                }
            }
        }

        /// Запросить показ чёткого фото по индексу (v7 — кэш готовых slint::Image
        /// и воркер). 4.3i — my_gen приходит снаружи (от switch_to_photo):
        /// одно поколение на переход делят миниатюра и чёткое фото — записи
        /// в единый слой сверяются с одним и тем же поколением. skip_depth
        /// протаскивается в задачу воркера (авто-скип битых файлов, 4.3e).
        /// 1) UI-кэш готовых slint::Image — МГНОВЕННО (дешёвый clone, без копирования).
        /// 2) Сырой RGBA в кэше — строим slint::Image ОДИН раз, сохраняем в UI-кэш,
        ///    показываем. При повторе — уже мгновенно из UI-кэша.
        /// 3) Мимо кэша — задача воркеру (1 поток).
        fn request_load(&self, index: i32, my_gen: u64, skip_depth: u32) {
            let idx = index as usize;
            let path = {
                let p = lock_or_recover(&self.photos);
                match p.get(idx) {
                    Some(ph) => ph.path.clone(),
                    None => return,
                }
            };
            // 1) UI-кэш готовых slint::Image — мгновенно, без копирования RGBA.
            if let Some(img) = self.image_cache.borrow().get(&path).cloned() {
                if self.generation.load(Ordering::SeqCst) == my_gen {
                    log::debug!(
                        "request_load: «{}» из UI-кэша Image — мгновенно",
                        path.display()
                    );
                    if let Some(w) = self.ui_weak.upgrade() {
                        // 4.4c-5 — ИНВАРИАНТ ЭКРАНА: пишем чёткое ТОЛЬКО если
                        // текущий viewer-index равен индексу задачи. Поколение
                        // сверяется выше, но его недостаточно: кэш-хиты разных
                        // индексов в одном поколении могли перебивать кадр.
                        if w.get_viewer_index() != index {
                            log::debug!(
                                "request_load(UI-кэш): индекс ушёл (задача={index}, текущий={}) — не пишем",
                                w.get_viewer_index()
                            );
                            return;
                        }
                        // 4.3g — размеры картинки для клампа «край в край» (contain-fit).
                        // size() — физические px; в формуле contain_scale DPI сокращается.
                        let sz = img.size();
                        w.set_viewer_img_w(sz.width as f32);
                        w.set_viewer_img_h(sz.height as f32);
                        w.set_viewer_image(img);
                        w.set_viewer_error("".into()); // 4.3e — успешный показ, гасим плашку.
                        log::debug!("[CONC] put: ui-cache idx={index} gen={my_gen}");
                    }
                    self.enqueue_preload(index);
                }
                return;
            }
            // 2) Сырой RGBA в кэше — строим slint::Image ОДИН раз, кэшируем, показываем.
            let cached_opt = lock_or_recover(&self.cache).get(&path).cloned();
            if let Some(cached) = cached_opt {
                if self.generation.load(Ordering::SeqCst) == my_gen {
                    log::debug!(
                        "request_load: «{}» из RGBA-кэша — строим Image",
                        path.display()
                    );
                    if let Some(w) = self.ui_weak.upgrade() {
                        // 4.4c-5 — ИНВАРИАНТ ЭКРАНА: та же сверка индекса.
                        if w.get_viewer_index() != index {
                            log::debug!(
                                "request_load(RGBA-кэш): индекс ушёл (задача={index}, текущий={}) — не пишем",
                                w.get_viewer_index()
                            );
                            return;
                        }
                        let (data, w_px, h_px) = cached;
                        let mut buf =
                            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w_px, h_px);
                        let pixels = buf.make_mut_slice();
                        for (dst, chunk) in pixels.iter_mut().zip(data.as_chunks::<4>().0) {
                            dst.r = chunk[0];
                            dst.g = chunk[1];
                            dst.b = chunk[2];
                            dst.a = chunk[3];
                        }
                        let img = slint::Image::from_rgba8(buf);
                        // Сохраняем в UI-кэш (с ограничением размера).
                        let mut ic = self.image_cache.borrow_mut();
                        if ic.len() >= IMAGE_CACHE_MAX {
                            // Удаляем произвольный элемент (простейшая eviction).
                            if let Some(k) = ic.keys().next().cloned() {
                                ic.remove(&k);
                            }
                        }
                        ic.insert(path.clone(), img.clone());
                        // 4.3g — размеры картинки для клампа «край в край».
                        w.set_viewer_img_w(w_px as f32);
                        w.set_viewer_img_h(h_px as f32);
                        w.set_viewer_image(img);
                        w.set_viewer_error("".into()); // 4.3e — успешный показ, гасим плашку.
                        log::debug!("[CONC] put: rgba-cache idx={index} gen={my_gen}");
                    }
                    self.enqueue_preload(index);
                }
                return;
            }
            // 3) Мимо кэша — задача воркеру. Миниатюра уже в viewer-image
            //    (единый слой, 4.3i); индикатор «Загрузка» убран (бесполезен и залипал).
            let _ = self.priority_tx.send(LoadTask::Photo {
                index,
                path,
                generation: my_gen,
                skip_depth,
            });
        }

        /// 4.4c-4 — ставит задачи на предзагрузку соседей ПО ТЕКУЩЕМУ ПОРЯДКУ.
        /// 3 соседа в каждую сторону; в random — соседи по ПЕРЕМЕШАННОМУ
        /// списку (позиции shuffle_pos±1..3), не линейные index±1 (раньше
        /// линейные чужие кадры перебивали текущий в random).
        /// Сосед кладётся ТОЛЬКО в кэш — на экран не пишется (это делает
        /// LoadTask::Photo при реальном переходе).
        fn enqueue_preload(&self, index: i32) {
            const PRELOAD_RADIUS: i32 = 3;
            let count = lock_or_recover(&self.photos).len() as i32;
            // В random соседи — по перемешанному списку от текущей позиции.
            let (order, pos) = {
                let ord = self.shuffle_order.borrow();
                match ord.as_ref() {
                    Some(o) => (Some(o.to_vec()), self.shuffle_pos.get()),
                    None => (None, 0),
                }
            };
            let broken = self.broken.borrow().clone();
            for ni in
                preload_neighbors(index, count, PRELOAD_RADIUS, order.as_deref(), pos, &broken)
            {
                let path = {
                    let p = lock_or_recover(&self.photos);
                    match p.get(ni as usize) {
                        Some(ph) => ph.path.clone(),
                        None => continue,
                    }
                };
                // Уже в кэше — не шлём.
                if lock_or_recover(&self.cache).contains(&path) {
                    continue;
                }
                let _ = self.bg_tx.send(LoadTask::Preload { path });
            }
        }

        // --- Этап 1 — слайдшоу: интеграция контроллера с viewer ---

        /// Skip-множество очереди слайдшоу: битые ∪ скрытые фильтром ∪
        /// не-избранные (при источнике «только ♥»). Единая точка (DRY).
        fn slideshow_skip_set(&self) -> std::collections::HashSet<i32> {
            let mut s = self.skip_set();
            let only_fav = self.slideshow.borrow().favorites_only();
            if only_fav {
                let p = lock_or_recover(&self.photos);
                for (i, ph) in p.iter().enumerate() {
                    if !self.favorites.is_favorite(&ph.path) {
                        s.insert(i as i32);
                    }
                }
            }
            s
        }

        /// Синхронизация таймера автоперехода с состоянием контроллера:
        /// таймер взводится ТОЛЬКО когда автопереход разрешён (идёт, не
        /// пауза, не hold, не ждём анимацию) — иначе останавливается.
        /// Единая точка планирования (KISS): вызывается после каждого
        /// изменения состояния (старт/пауза/переход/событие анимации).
        fn slideshow_sync_timer(&self) {
            let ss = self.slideshow.borrow();
            let allowed = ss.is_running() && !ss.is_paused() && !ss.is_hold() && !ss.is_anim_wait();
            drop(ss);
            if !allowed {
                self.slideshow_timer.stop();
                return;
            }
            let interval = self.slideshow.borrow().interval();
            // Weak на сам контекст: таймер не должен держать его вечно
            // (Rc-цикл). До заполнения self_weak (первый sync до создания
            // контекста) таймер не взводится — слайдшоу ещё не мог идти.
            let Some(weak) = self.self_weak.borrow().clone() else {
                self.slideshow_timer.stop();
                return;
            };
            self.slideshow_timer
                .start(slint::TimerMode::Repeated, interval, move || {
                    let Some(ctx) = weak.upgrade() else { return };
                    ctx.slideshow_auto_tick();
                });
        }

        /// Тик таймера: автопереход к следующему элементу очереди.
        /// Двойная защита: колбэк таймера живёт в UI-потоке, но контроллер
        /// мог остановиться между тиками — auto_advance вернёт None.
        fn slideshow_auto_tick(&self) {
            let count = lock_or_recover(&self.photos).len() as i32;
            let skip = self.slideshow_skip_set();
            let step = self.slideshow.borrow_mut().auto_advance(count, &skip);
            self.slideshow_apply_step(step);
        }

        /// Применить решение контроллера: переход к элементу (через тот
        /// же единый switch_to_photo — без fade/slide-анимаций) или стоп
        /// (гасим панель, таймер уже остановлен sync'ом).
        fn slideshow_apply_step(&self, step: Option<Step>) {
            match step {
                Some(Step::Show(idx)) => {
                    log::debug!("slideshow: переход → index={idx}");
                    if let Some(w) = self.ui_weak.upgrade() {
                        w.set_viewer_index(idx);
                        w.set_viewer_zoom(1.0);
                        w.set_viewer_offset_x(0.0);
                        w.set_viewer_offset_y(0.0);
                        // Этап 1 — подсветка ♥ нового элемента.
                        let fav = {
                            let p = lock_or_recover(&self.photos);
                            p.get(idx.max(0) as usize)
                                .map(|ph| self.favorites.is_favorite(&ph.path))
                                .unwrap_or(false)
                        };
                        w.set_viewer_favorite(fav);
                    }
                    self.last_direction.store(1, Ordering::SeqCst);
                    self.switch_to_photo(idx, 0, true);
                    self.slideshow_after_switch(idx);
                }
                Some(Step::Finished) => {
                    log::info!("slideshow: очередь исчерпана — стоп");
                    self.slideshow_stop_ui();
                }
                None => {}
            }
            self.slideshow_sync_timer();
        }

        /// Пост-обработка перехода слайдшоу: анимированный элемент (GIF/
        /// видео) либо БЛОКИРУЕТ автопереход (loop: играет по кругу,
        /// переход только по ручной стрелке — требование заказчика),
        /// либо переводит контроллер в ожидание конца проигрывания
        /// (без loop: таймер молчит, аниматор пришлёт Finished).
        /// Статика — таймер продолжает тикать.
        fn slideshow_after_switch(&self, idx: i32) {
            let ext = {
                let p = lock_or_recover(&self.photos);
                p.get(idx.max(0) as usize)
                    .and_then(|ph| {
                        ph.path
                            .extension()
                            .and_then(|e| e.to_str().map(|s| s.to_string()))
                    })
                    .unwrap_or_default()
            };
            if is_animated_ext(&ext) {
                let loop_on = self.settings.loop_animation_on();
                let mut ss = self.slideshow.borrow_mut();
                if loop_on {
                    ss.set_hold(true);
                    ss.set_anim_wait(false);
                    log::debug!(
                        "slideshow: элемент {idx} loop-анимация — автопереход заблокирован"
                    );
                } else {
                    ss.set_anim_wait(true);
                    log::debug!("slideshow: элемент {idx} анимированный — жду конца проигрывания");
                }
            }
            self.slideshow_sync_ui();
        }

        /// Обновить UI-свойства слайдшоу из контроллера — ЕДИНЫЙ источник
        /// истины (DRY): колбэки меняют контроллер и зовут sync, а не пишут
        /// свойства вручную. Slint дедуплицирует одинаковые записи.
        fn slideshow_sync_ui(&self) {
            let ss = self.slideshow.borrow();
            if let Some(w) = self.ui_weak.upgrade() {
                w.set_slideshow_active(ss.is_running());
                w.set_slideshow_paused(ss.is_paused());
                w.set_slideshow_order(ss.order().as_str().into());
                w.set_slideshow_repeat(ss.repeat());
                w.set_slideshow_favorites_only(ss.favorites_only());
                w.set_slideshow_interval(clamp_interval(ss.interval().as_secs() as i32));
            }
        }

        /// Полный стоп слайдшоу: контроллер + UI + таймер.
        fn slideshow_stop_ui(&self) {
            self.slideshow.borrow_mut().stop();
            self.slideshow_sync_ui();
            self.slideshow_sync_timer();
        }

        /// 0.7.1 — всплывающее уведомление слайдшоу (тост): пишет текст в
        /// свойство slideshow-toast и взводит SingleShot-таймер 2 сек (как
        /// controls_timer), который очищает текст — тост плавно гаснет
        /// (opacity в lock.slint). Видимость тоста НЕ связана с
        /// controls-visible: уведомление видно, даже если мышь не двигалась
        /// и кнопки погасли.
        fn slideshow_show_toast(&self, text: &str) {
            if let Some(w) = self.ui_weak.upgrade() {
                w.set_slideshow_toast(text.into());
            }
            let weak = self.ui_weak.clone();
            self.slideshow_toast_timer.start(
                slint::TimerMode::SingleShot,
                std::time::Duration::from_millis(SLIDESHOW_TOAST_MS),
                move || {
                    if let Some(w) = weak.upgrade() {
                        w.set_slideshow_toast("".into());
                    }
                },
            );
        }
    }

    // 4.3i — единый контекст вьюера: колбэки открытия, next/prev и скипа
    // работают только через него (Rc-клон в каждое замыкание) — состояние
    // в одном месте, схема перехода одна (DRY/KISS).
    let viewer_ctx = Rc::new(ViewerCtx {
        photos: photos.clone(),
        ui_weak: ui.as_weak(),
        cache: viewer_cache.clone(),
        image_cache: image_cache.clone(),
        generation: viewer_generation.clone(),
        last_direction: last_direction.clone(),
        priority_tx: priority_tx.clone(),
        bg_tx: bg_tx.clone(),
        nav_mode: Rc::new(RefCell::new(NavMode::Edge)), // 4.4a — до края по умолчанию
        shuffle_order: RefCell::new(None),              // 4.4c — строится при random
        shuffle_pos: Cell::new(0),
        broken: Rc::new(RefCell::new(std::collections::HashSet::new())), // 4.4c-3
        filtered_out: RefCell::new(std::collections::HashSet::new()), // 4.7j — листание по фильтру
        anim_playing: Arc::new(Mutex::new(None)), // 4.7a-fix2 — аниматор владеет слоем
        settings: global_settings.clone(),        // 4.7a-fix2 — анимация из перехода
        anim_cache: Arc::new(Mutex::new(AnimFramesCache::new(ANIM_CACHE_MAX_BYTES))), // 4.7c
        playback: Arc::new(AnimPlayback::new()),  // 4.7d — панель управления
        slideshow: Rc::new(RefCell::new(Slideshow::new())), // Этап 1 — контроллер
        slideshow_timer: slint::Timer::default(), // Этап 1 — таймер автоперехода
        slideshow_toast_timer: slint::Timer::default(), // 0.7.1 — таймер тоста
        favorites: favorites_store.clone(),       // Этап 2 — персистентное избранное
        self_weak: RefCell::new(None),            // Этап 1 — заполняется ниже
    });
    // Этап 1 — self-weak: таймеру нужен контекст, Rc-цикл недопустим.
    *viewer_ctx.self_weak.borrow_mut() = Some(Rc::downgrade(&viewer_ctx));

    // 0.7.0 — настройки слайдшоу из settings.json применяются к
    // контроллеру ОДИН раз при старте (загрузка — в crate::settings::load,
    // кламп интервала — там же). Временное состояние (running/paused/hold)
    // НЕ сохраняется — контроллер стартует чистым, как раньше.
    {
        let interval = global_settings.slideshow_interval.load(Ordering::Relaxed) as i32;
        let random = global_settings.slideshow_random.load(Ordering::Relaxed);
        let repeat = global_settings.slideshow_repeat.load(Ordering::Relaxed);
        let mut ss = viewer_ctx.slideshow.borrow_mut();
        ss.set_interval(interval);
        ss.set_order(if random {
            SlideshowOrder::Random
        } else {
            SlideshowOrder::Sequential
        });
        ss.set_repeat(repeat);
        drop(ss);
        viewer_ctx.slideshow_sync_ui();
        log::info!(
            "slideshow: настройки из settings.json — интервал {interval} сек, порядок {}, повтор={repeat}",
            if random { "random" } else { "sequential" }
        );
    }

    /// Этап 2 — открыть просмотрщик на списке ИЗБРАННОГО: photos :=
    /// доступные пути из хранилища (порядок добавления), чистые skip-наборы,
    /// edge-листание. `click_path` — путь карточки, по которой кликнули
    /// (None → первое фото списка). Экран избранного НЕ закрывается:
    /// после Esc пользователь возвращается на него. Возвращает false,
    /// если показывать нечего (пусто/путь не найден).
    fn open_favorites_viewer(
        ctx: &Rc<ViewerCtx>,
        favorites: &std::rc::Rc<crate::favorites::JsonFavoritesStore>,
        click_path: Option<String>,
    ) -> bool {
        // Снапшот избранного: только ДОСТУПНЫЕ пути (недоступные нечем
        // показать — они остаются карточками-пометками на экране).
        let fav_photos: Vec<Photo> = favorites
            .favorites()
            .into_iter()
            .filter(|p| p.exists())
            .map(|p| Photo {
                file_name: p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default(),
                path: p,
                size_bytes: 0,
                modified: 0,
            })
            .collect();
        if fav_photos.is_empty() {
            return false;
        }
        let index = match click_path {
            Some(s) => fav_photos
                .iter()
                .position(|ph| ph.path.to_string_lossy() == s),
            None => Some(0),
        };
        let Some(index) = index else {
            return false;
        };
        let index = index as i32;
        *lock_or_recover(&ctx.photos) = fav_photos;
        // Чистые skip-наборы: список уже отфильтрован по существованию,
        // битых/скрытых фильтром в нём нет; режим проекта не применим.
        ctx.broken.borrow_mut().clear();
        *ctx.filtered_out.borrow_mut() = std::collections::HashSet::new();
        ctx.set_nav(NavMode::Edge);
        if let Some(w) = ctx.ui_weak.upgrade() {
            w.set_viewer_index(index);
            w.set_show_viewer(true);
            w.set_viewer_zoom(1.0);
            w.set_viewer_offset_x(0.0);
            w.set_viewer_offset_y(0.0);
            // Всё в списке — избранное: ♥ подсвечен.
            w.set_viewer_favorite(true);
            w.window().set_fullscreen(true);
            log::info!("viewer: fullscreen ON");
        }
        ctx.last_direction.store(1, Ordering::SeqCst);
        ctx.switch_to_photo(index, 0, true);
        true
    }

    /// Подпись режима ресайза для логов [CONC]: «1 поток» или «ultra N потоков».
    /// Читает атомики настроек на момент вызова (без блокировок).
    fn resize_mode_label(settings: &crate::settings::GlobalSettings) -> String {
        let (on, threads) = settings.snapshot();
        if on {
            format!("ultra {threads} потоков")
        } else {
            "1 поток".to_string()
        }
    }

    /// Загружает полное изображение по пути и возвращает сырые RGBA-данные (Send).
    /// Downscale до VIEWER_MAX_SIZE для скорости. Результат кэшируется.
    /// Декодирование обёрнуто в catch_unwind: битый/нестандартный файл не должен
    /// паниковать и отравлять мьютекс — ошибка возвращается как Err.
    /// 4.6c (Фаза 2): при включённой «Ультра-скорости» downscale идёт через
    /// fast_image_resize (SIMD) на N ядрах (rayon-пул с числом потоков из
    /// настройки); выключена — прежний однопоточный image::resize (KISS:
    /// тяжёлый путь меняется ТОЛЬКО при явном желании пользователя).
    fn load_full_image(
        path: std::path::PathBuf,
        cache: Arc<Mutex<ViewerCache>>,
        settings: &crate::settings::GlobalSettings,
    ) -> Result<(Vec<u8>, u32, u32), String> {
        log::trace!("load_full_image: запрос «{}»", path.display());
        // Проверяем кэш. ВАЖНО: guard освобождается сразу после клонирования —
        // не держим блокировку дольше нужного (правило: не вызывать функции,
        // которые сами берут тот же Mutex, пока держим guard).
        let cached_opt = lock_or_recover(&cache).get(&path).cloned();
        if let Some(cached) = cached_opt {
            log::trace!("load_full_image: есть в кэше «{}»", path.display());
            return Ok(cached);
        }
        log::debug!("load_full_image: мимо кэша, декодирую «{}»", path.display());
        let start = std::time::Instant::now();
        // Декодирование в панико-безопасной обёртке. Декодер может паниковать
        // на некоторых файлах; ловим панику, чтобы не отравить мьютекс.
        // 4.7L-2b — декод ПО СИГНАТУРЕ (decode_image_by_signature): webp,
        // названный .jpg, раньше получал JPEG-декодер и падал; теперь
        // формат выбирается по магическим байтам, расширение не важно.
        let decode = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::media::decode_image_by_signature(&path)
                .map_err(|e| format!("Ошибка загрузки: {e}"))
        }))
        .map_err(|_| format!("Паника при декодировании: {}", path.display()))?;
        let img = decode?;
        // Downscale, если фото больше максимума. 4.6c — ДВА режима:
        // «Ультра-скорость» ВКЛ → fast_image_resize на N ядрах (SIMD);
        // ВЫКЛ (по умолчанию) → прежний однопоточный Triangle.
        let (ultra_on, ultra_threads) = settings.snapshot();
        let img = if img.width() > VIEWER_MAX_SIZE || img.height() > VIEWER_MAX_SIZE {
            log::debug!(
                "load_full_image: downscale {}x{} → ≤{VIEWER_MAX_SIZE} ({} режим)",
                img.width(),
                img.height(),
                if ultra_on { "ultra" } else { "1 поток" }
            );
            if ultra_on {
                resize_ultra(img, ultra_threads, settings)?
            } else {
                img.resize(
                    VIEWER_MAX_SIZE,
                    VIEWER_MAX_SIZE,
                    image::imageops::FilterType::Triangle,
                )
            }
        } else {
            img
        };
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        let data = rgba.into_raw();
        log::debug!(
            "load_full_image: декодировано «{}» {w}x{h} за {:?}",
            path.display(),
            start.elapsed()
        );
        // Сохраняем в кэш (короткая блокировка).
        lock_or_recover(&cache).put(path, (data.clone(), w, h));
        Ok((data, w, h))
    }

    /// 4.7a — верхний лимит кадров анимации в памяти. GIF на 1000 кадров
    /// 2560×2560 — это гигабайты RGBA; без лимта можно уронить ноут по
    /// памяти. 200 кадров хватает практически любой осмысленной анимации;
    /// длинные обрежутся (лучше обрезать, чем OOM).
    const ANIM_MAX_FRAMES: usize = 200;

    /// 4.7a-fix4 — квант сна аниматора: пауза кадра дробится на куски
    /// ≤30 мс, после каждого куска сверяется поколение. Старый аниматор
    /// умирает за ≤30 мс после нового перехода — зомби-потоки, каждый
    /// со своим invoke в очередь UI, не копятся.
    const ANIM_SLEEP_QUANTUM_MS: u64 = 30;

    /// 4.7a — декодирует ВСЕ кадры анимированного файла (GIF/APNG/WEBP)
    /// через AnimationDecoder крейта image. Не-анимированный файл или
    /// формат без анимации → Ok(vec![]) (пусто = показывать статично,
    /// как раньше). Ошибка декодирования НЕ фатальна: Err → файл
    /// покажется обычным путём через load_full_image (фолбэк).
    fn decode_animated_frames(path: &std::path::Path) -> Result<Vec<AnimFrame>, String> {
        use image::AnimationDecoder;
        // Открываем по расширению: image::open не отдаёт AnimationDecoder,
        // нужен конкретный кодек. GIF — самое частое; APNG и WEBP — бонус.
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        let file = std::fs::File::open(path).map_err(|e| format!("анимация: открыть файл: {e}"))?;
        let reader = std::io::BufReader::new(file);
        let frames_iter = match ext.as_str() {
            "gif" => {
                let dec = image::codecs::gif::GifDecoder::new(reader)
                    .map_err(|e| format!("анимация: GIF декодер: {e}"))?;
                dec.into_frames()
            }
            "png" | "apng" => {
                // APNG: PngDecoder::apng() — публичный конструктор обёртки
                // (возвращает Result). Обычный PNG отдаст 0-1 кадров —
                // статика, отфильтруется проверкой len <= 1 ниже.
                let png = image::codecs::png::PngDecoder::new(reader)
                    .map_err(|e| format!("анимация: PNG декодер: {e}"))?;
                let dec = png
                    .apng()
                    .map_err(|e| format!("анимация: APNG обёртка: {e}"))?;
                dec.into_frames()
            }
            "webp" => {
                let dec = image::codecs::webp::WebPDecoder::new(reader)
                    .map_err(|e| format!("анимация: WEBP декодер: {e}"))?;
                dec.into_frames()
            }
            _ => return Ok(vec![]), // не анимированный формат — статика
        };
        let mut frames = Vec::new();
        for f in frames_iter {
            let f = f.map_err(|e| format!("анимация: кадр: {e}"))?;
            // 4.7a-fix4 — единицы дроби УЖЕ миллисекунды (см. anim_delay_ms):
            // формула с ×1000 ошибочно трактовала их как секунды.
            let delay_ms = anim_delay_ms(f.delay().numer_denom_ms());
            let rgba = f.into_buffer();
            let (w, h) = rgba.dimensions();
            frames.push(AnimFrame {
                data: rgba.into_raw(),
                w,
                h,
                delay_ms,
            });
            if frames.len() >= ANIM_MAX_FRAMES {
                log::warn!("анимация: {ANIM_MAX_FRAMES} кадров — обрезаем (защита памяти)");
                break;
            }
        }
        // 1 кадр = не анимация (статичный PNG через APNG-путь и т.п.).
        if frames.len() <= 1 {
            return Ok(vec![]);
        }
        // 4.7a-fix4 — сводка задержек в лог: единицы и длительность цикла
        // видны сразу, «замер» диагностируется без ручного пересчёта.
        let sum_ms: u64 = frames.iter().map(|f| f.delay_ms).sum();
        let dmin = frames.iter().map(|f| f.delay_ms).min().unwrap_or(0);
        let dmax = frames.iter().map(|f| f.delay_ms).max().unwrap_or(0);
        log::info!(
            "анимация: {} кадров, {}x{}, задержки {}..{} мс, цикл ~{} мс",
            frames.len(),
            frames.first().map(|f| f.w).unwrap_or(0),
            frames.first().map(|f| f.h).unwrap_or(0),
            dmin,
            dmax,
            sum_ms
        );
        Ok(frames)
    }

    /// 4.7a/4.7d — поток-аниматор: проигрывает кадры в UI-поток. Живёт в
    /// ОТДЕЛЬНОМ потоке (воркер не блокируется), между кадрами спит
    /// delay_ms. Каждый кадр отдаётся через invoke_from_event_loop со
    /// сверкой ПОКОЛЕНИЯ (как у воркера): пользователь ушёл на другое
    /// фото → поколение сменилось → аниматор молча завершается, чужие
    /// кадры на экран не попадут (инвариант «кадр = viewer-index»
    /// сохранён — кадр анимации пишется только когда поколение живо).
    /// 4.7d — аниматор УПРАВЛЯЕМЫЙ: на каждом шаге читает AnimPlayback
    /// (пауза/скорость/перемотка из панели) и пишет текущий кадр (бегунок
    /// перемотки двигается за анимацией). «Зациклить» — иконка-тумблер
    /// на панели (4.7d), читается на каждом проходе.
    // 8 аргументов — всё, что нужно потоку; структура лишь добавила бы
    // шум (осознанное исключение, KISS).
    #[allow(clippy::too_many_arguments)]
    fn spawn_animator(
        frames: Vec<AnimFrame>,
        index: i32,
        my_gen: u64,
        generation: Arc<AtomicU64>,
        ui_weak: slint::Weak<GalleryScreen>,
        settings: Arc<crate::settings::GlobalSettings>,
        anim_playing: Arc<Mutex<Option<(i32, u64)>>>,
        playback: Arc<AnimPlayback>,
    ) {
        std::thread::spawn(move || {
            log::debug!(
                "[ANIM] аниматор запущен: idx={index} gen={my_gen} кадров={}",
                frames.len()
            );
            let total = frames.len();
            // 4.7a-fix2 — заявляем владение слоем (в UI-потоке): пока
            // anim_playing == (index, my_gen), статичные писатели не
            // трогают viewer-image. Чистим при любом выходе.
            // 4.7d — заодно включаем панель анимации (anim-active),
            // максимум бегунка и сброс позиции/паузы (скорость живёт).
            {
                let ap = anim_playing.clone();
                let ui_weak_start = ui_weak.clone();
                let total_i32 = total as i32;
                let _ = slint::invoke_from_event_loop(move || {
                    *lock_or_recover(&ap) = Some((index, my_gen));
                    if let Some(w) = ui_weak_start.upgrade() {
                        w.set_anim_active(true);
                        // 4.7b-2-fix — GIF: режим КАДРОВ (не видео).
                        w.set_anim_is_video(false);
                        w.set_anim_total(total_i32);
                        w.set_anim_frame(0);
                        w.set_anim_paused(false);
                    }
                });
            }
            playback.set_total(total);
            playback.set_frame(0);
            playback.set_paused(false);
            let mut cur: usize = 0;
            // 4.7a-fix4 — единая точка выхода: после break 'anim слой
            // освобождается ОДИН раз (DRY). 4.7d-fix — выход ЕДИНСТВЕННЫЙ:
            // смена поколения (уход с фото); конец прохода теперь НЕ
            // убивает поток, а ставит автопаузу — флага причины больше нет.
            'anim: loop {
                // 4.7d — перемотка: забрать запрос (один раз, атомарно),
                // прыгнуть на кадр. Кламп по числу кадров.
                if let Some(seek_to) = playback.take_seek() {
                    cur = seek_to.clamp(0, total as i32 - 1) as usize;
                }
                // Поколение сменилось — пользователь ушёл, стоп.
                // 4.7a-fix3 — сверка ДО показа кадра: первый кадр
                // проверяется мгновенно после старта аниматора.
                if generation.load(Ordering::SeqCst) != my_gen {
                    break 'anim;
                }
                let f = &frames[cur];
                let gen = generation.clone();
                // 4.7d-fix — клон кадра под СВОИМ именем: затенение
                // внешнего ui_weak ломало автопаузу ниже (borrow after move).
                let ui_weak_frame = ui_weak.clone();
                let (data, w, h) = (f.data.clone(), f.w, f.h);
                // 4.8 — покадровый лог на TRACE: виден только на уровне
                // «Подробный» (для обычного пользователя лог чистый).
                log::trace!(
                    "[ANIM] кадр {}/{} idx={index} gen={my_gen} (пауза {} мс)",
                    cur + 1,
                    total,
                    f.delay_ms
                );
                playback.set_frame(cur);
                let _ = slint::invoke_from_event_loop(move || {
                    // Двойная сверка (как у воркера): поколение + индекс.
                    let cur_gen = gen.load(Ordering::SeqCst);
                    if cur_gen != my_gen {
                        log::debug!("[ANIM] кадр отсечён в UI (поколение {cur_gen} ≠ {my_gen})");
                        return;
                    }
                    if let Some(w_ui) = ui_weak_frame.upgrade() {
                        if w_ui.get_viewer_index() != index {
                            log::trace!("[ANIM] кадр отсечён в UI (индекс ушёл)");
                            return; // индекс ушёл — не показываем
                        }
                        let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
                        let pixels = buf.make_mut_slice();
                        for (dst, chunk) in pixels.iter_mut().zip(data.as_chunks::<4>().0) {
                            dst.r = chunk[0];
                            dst.g = chunk[1];
                            dst.b = chunk[2];
                            dst.a = chunk[3];
                        }
                        w_ui.set_viewer_img_w(w as f32);
                        w_ui.set_viewer_img_h(h as f32);
                        w_ui.set_viewer_image(slint::Image::from_rgba8(buf));
                        // 4.7d — двигаем бегунок перемотки за анимацией.
                        w_ui.set_anim_frame(cur as i32);
                        log::trace!("[ANIM] кадр НА ЭКРАНЕ idx={index}");
                    }
                });
                // 4.7a-fix3/fix4 — пауза ПОСЛЕ показа, квантами ≤30 мс со
                // сверкой поколения: старый аниматор умирает за ≤30 мс.
                // 4.7d — пауза делится на скорость (×2 = вдвое быстрее),
                // а is_paused крутит цикл вхолостую (кадр висит).
                let mut left = effective_delay_ms(f.delay_ms, playback.speed_tenths());
                while left > 0 {
                    if playback.is_paused() {
                        // Пауза: спим тиками 30 мс, кадр не меняется.
                        std::thread::sleep(std::time::Duration::from_millis(ANIM_SLEEP_QUANTUM_MS));
                        // Пауза не отменяет сверки поколения и перемотки:
                        // ушёл с фото / потянул бегунок — реагируем.
                        if generation.load(Ordering::SeqCst) != my_gen {
                            break 'anim;
                        }
                        if let Some(seek_to) = playback.take_seek() {
                            cur = seek_to.clamp(0, total as i32 - 1) as usize;
                            break; // прыжок — сразу показать новый кадр
                        }
                        continue;
                    }
                    let quantum = left.min(ANIM_SLEEP_QUANTUM_MS);
                    std::thread::sleep(std::time::Duration::from_millis(quantum));
                    if generation.load(Ordering::SeqCst) != my_gen {
                        break 'anim;
                    }
                    // Перемотка во время паузы кадра — прерываем ожидание.
                    if let Some(seek_to) = playback.take_seek() {
                        cur = seek_to.clamp(0, total as i32 - 1) as usize;
                        break;
                    }
                    left -= quantum;
                }
                // Прыжок перемотки прервал паузу кадра — без инкремента.
                if playback.take_seek().is_some() {
                    continue;
                }
                // 4.7d-fix — конец прохода без зацикливания: НЕ умираем —
                // встаём на АВТОПАУЗУ на последнем кадре (панель жива,
                // кнопка показывает ▶, можно перемотать/продолжить).
                // Поток умирает ТОЛЬКО по смене поколения (уход с фото).
                if cur + 1 >= total {
                    if !settings.loop_animation_on() {
                        playback.set_paused(true);
                        let ui_weak_pause = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = ui_weak_pause.upgrade() {
                                w.set_anim_paused(true);
                                // Этап 1 — слайдшоу: анимация доиграла без
                                // loop → сообщить контроллеру (переход к
                                // следующему элементу очереди).
                                w.invoke_slideshow_anim_event(index, AnimEvent::Finished.code());
                            }
                        });
                        log::debug!(
                            "[ANIM] конец прохода — автопауза на кадре {}/{}",
                            cur + 1,
                            total
                        );
                        // cur остаётся на последнем кадре; цикл продолжит
                        // крутиться по паузе (тики 30мс) — ждёт ▶ или уход.
                    } else {
                        // Этап 1 — loop: слайдшоу блокирует автопереход
                        // (повторные коды Hold контроллером игнорируются).
                        let ui_weak_hold = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = ui_weak_hold.upgrade() {
                                w.invoke_slideshow_anim_event(index, AnimEvent::Hold.code());
                            }
                        });
                        cur = 0; // по кругу
                    }
                } else {
                    cur += 1;
                }
            }
            // Единая точка выхода: освобождение слоя.
            // 4.7d-fix — сверка поколения: СТАРЫЙ аниматор (его поколение
            // уже неактуально) НЕ гасит панель нового перехода — иначе
            // панель моргала при листании (старый писал false ПОСЛЕ
            // того как новый написал true).
            log::debug!("[ANIM] аниматор остановлен (поколение ушло): idx={index}");
            let ap = anim_playing.clone();
            let gen_exit = generation.clone();
            let _ = slint::invoke_from_event_loop(move || {
                *lock_or_recover(&ap) = None;
                // Гасим панель ТОЛЬКО если наше поколение всё ещё актуально.
                if gen_exit.load(Ordering::SeqCst) != my_gen {
                    return; // ушёл на другое фото — панель принадлежит новому
                }
                if let Some(w) = ui_weak.upgrade() {
                    w.set_anim_active(false);
                    w.set_anim_paused(false);
                }
            });
        });
    }

    /// 4.6c (Фаза 2) — ускоренный downscale для «Ультра-скорости»:
    /// fast_image_resize (SIMD-инструкции процессора) на N ядрах.
    /// Число потоков задаётся ЯВНО пулом rayon — крейт берёт потоки из
    /// текущего пула (current_num_threads), поэтому ограничиваем
    /// ThreadPoolBuilder'ом ровно настройкой пользователя, не хватая
    /// все ядра системы без спроса.
    /// Фильтр Bilinear ≈ прежний Triangle (быстрый, мягкий) — качество
    /// картинки не меняется, меняется только скорость.
    /// Любая ошибка крейта — Err (файл покажется через обычный путь).
    fn resize_ultra(
        img: image::DynamicImage,
        threads: usize,
        settings: &crate::settings::GlobalSettings,
    ) -> Result<image::DynamicImage, String> {
        let threads = threads.max(1);
        // 1) image → сырой RGBA8 (fast_image_resize работает с буферами).
        let rgba = img.to_rgba8();
        let (src_w, src_h) = rgba.dimensions();
        // 2) Целевой размер — как у image::resize: вписать в квадрат
        //    VIEWER_MAX_SIZE с сохранением пропорций.
        let (dst_w, dst_h) = fit_into_max(src_w, src_h, VIEWER_MAX_SIZE);
        // 4.6c-fix2 [CONC] — видимость: пул создан именно на N потоков
        // (настройка), картинка такого-то размера. Реальную занятость ядер
        // показывает ОС (Диспетчер задач → ЦП), приложение её не знает.
        log::debug!(
            "[CONC] ultra: пул {threads} потоков, картинка {src_w}x{src_h} → {dst_w}x{dst_h}"
        );
        // 4.6c-fix3 — детальная статистика ТОЛЬКО под галкой «Отладка»
        // (ВЫКЛ по умолчанию у всех): сколько полос rayon реально возьмёт
        // = сколько потоков максимум будет молотить эту картинку. Формула
        // та же, что внутри fast_image_resize: площадь/1024, но не больше
        // высоты и не больше пула. Для мелких картинок полос меньше —
        // часть ядер простаивает (это честно видно в логе).
        if settings.debug_stats_on() {
            let area_parts = (src_w as u64 * src_h as u64) / 1024;
            let strips = area_parts.min(src_h as u64).min(threads as u64).max(1);
            log::debug!(
                "[CONC] ultra: работало полос {strips} (из пула {threads}) — столько потоков молотило картинку"
            );
        }
        // 3) Собираем исходник/приёмник крейта из сырых буферов.
        let src = fast_image_resize::images::Image::from_vec_u8(
            src_w,
            src_h,
            rgba.into_raw(),
            fast_image_resize::PixelType::U8x4,
        )
        .map_err(|e| format!("ultra: исходный буфер: {e}"))?;
        let mut dst =
            fast_image_resize::images::Image::new(dst_w, dst_h, fast_image_resize::PixelType::U8x4);
        let options = fast_image_resize::ResizeOptions::new()
            .resize_alg(fast_image_resize::ResizeAlg::Convolution(
                fast_image_resize::FilterType::Bilinear,
            ))
            .use_alpha(false);
        // 4) Ресайз в пуле rayon с ЯВНЫМ числом потоков (настройка).
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .map_err(|e| format!("ultra: пул потоков: {e}"))?;
        pool.install(|| {
            fast_image_resize::Resizer::new()
                .resize(&src, &mut dst, &options)
                .map_err(|e| format!("ultra: ресайз: {e}"))
        })?;
        // 5) Буфер → обратно в image::DynamicImage (RGBA8).
        let buf = dst.into_vec();
        let out = image::RgbaImage::from_raw(dst_w, dst_h, buf)
            .ok_or_else(|| "ultra: буфер результата не сошёлся по размеру".to_string())?;
        Ok(image::DynamicImage::ImageRgba8(out))
    }

    /// Целевые размеры вписывания в квадрат max×max с сохранением
    /// пропорций (та же арифметика, что у image::resize с bounding box).
    fn fit_into_max(src_w: u32, src_h: u32, max: u32) -> (u32, u32) {
        if src_w.max(src_h) <= max {
            return (src_w, src_h); // и так влезает — ресайз не нужен
        }
        let scale = max as f64 / src_w.max(src_h) as f64;
        let w = (src_w as f64 * scale).round() as u32;
        let h = (src_h as f64 * scale).round() as u32;
        // Защита от нуля при экстремальных пропорциях.
        (w.max(1), h.max(1))
    }

    // (v6) load_viewer_image и preload_neighbors удалены — их заменили
    // воркер-поток (цикл приёма LoadTask) и enqueue_preload (шлёт в канал).
    // Это убирает std::thread::spawn на каждую задачу — теперь всегда 1 поток.

    /// 4.4b — строит карточку галереи из миниатюры (RGBA → SharedPixelBuffer
    /// → slint::Image). Раньше этот код копировался в 3 местах (scan_and_show,
    /// открытие сессии, досскан) — теперь одно место (DRY).
    /// 4.7h — is_broken: файл битый (декод провалился, показана заглушка
    /// «крест»); такие карточки видны только при галочке «⚠ Битые».
    fn thumb_item_from(t: crate::core::models::Thumbnail, is_broken: bool) -> ThumbItem {
        let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(t.width, t.height);
        let pixels = buf.make_mut_slice();
        for (dst, chunk) in pixels.iter_mut().zip(t.data.as_chunks::<4>().0) {
            dst.r = chunk[0];
            dst.g = chunk[1];
            dst.b = chunk[2];
            dst.a = chunk[3];
        }
        ThumbItem {
            file_name: t
                .source_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
                .into(),
            source_path: t.source_path.to_string_lossy().to_string().into(),
            image: slint::Image::from_rgba8(buf),
            is_broken,
        }
    }

    /// 4.7e — проходит ли миниатюра фильтр расширений (по ПУТИ файла).
    /// Чистая функция: (галочки из UI) × (путь) → да/нет.
    /// 4.7h — БИТЫЕ (is_broken) показываются ТОЛЬКО при включённой
    /// галочке «⚠ Битые» (по умолчанию выключена — битые скрыты).
    fn passes_filter(w: &GalleryScreen, path: &str, is_broken: bool) -> bool {
        if is_broken {
            return w.get_filter_broken();
        }
        let ext = path
            .rsplit('.')
            .next()
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "jpg" | "jpeg" => w.get_filter_jpg(),
            "png" => w.get_filter_png(),
            "gif" => w.get_filter_gif(),
            "bmp" => w.get_filter_bmp(),
            "webp" => w.get_filter_webp(),
            "mp4" => w.get_filter_mp4(),
            "webm" => w.get_filter_webm(),
            "mov" => w.get_filter_mov(),
            "mkv" => w.get_filter_mkv(),
            "avi" => w.get_filter_avi(),
            _ => true, // неизвестное расширение — показываем (не теряем)
        }
    }

    /// 4.7e — пересобрать ОТОБРАЖАЕМУЮ модель из ПОЛНОЙ (Slint-модель
    /// full-thumbnails) по фильтру. Вызывается при смене галочек.
    fn rebuild_filtered_thumbnails(w: &GalleryScreen) {
        use slint::Model;
        let full = w.get_full_thumbnails();
        let filtered: Vec<ThumbItem> = full
            .iter()
            .filter(|it| passes_filter(w, it.source_path.as_ref(), it.is_broken))
            .collect();
        // Заменяем модель целиком — сетка перерисуется.
        w.set_thumbnails(slint::ModelRc::new(slint::VecModel::from(filtered)));
    }

    /// 4.4b — ПОРЦИОННАЯ загрузка миниатюр в галерею (чинит «тупит 30-60 сек»
    /// на 10k фото). Первый батч (FIRST_BATCH=200) заменяет модель — сетка
    /// оживает сразу; остальные добавляются батчами по BATCH=150 в фоне
    /// через invoke_from_event_loop, между батчами UI успевает отрисовать
    /// кадр (не давится одним куском на 10k карточек).
    /// gallery_gen — поколение галереи: батчи старого проекта отменяются,
    /// если открыли другой (иначе чужие миниатюры подмешаются в сетку).
    /// Хэндл VecModel (не-Send) живёт в UI-потоке — фон добирается до него
    /// через invoke_from_event_loop, где берёт модель из UI и downcast'ит.
    /// 4.7e — батчи пишут в ПОЛНУЮ Slint-модель (full-thumbnails);
    /// отображаемая (thumbnails) — только прошедшие фильтр.
    /// 4.7k — БЫСТРЫЙ ПУТЬ: тёплый PNG-кэш читается без декода (rayon),
    /// видео с холодным кэшем получает мгновенную заглушку «play» —
    /// MF-декод НЕ тормозит первый показ (277 видео × сотни мс = «чёрное
    /// окно» вместо сетки). Настоящие кадры строит видео-проход ПОСЛЕ
    /// батчей: декод + ЗАПИСЬ в PNG-кэш — второй запуск мгновенный.
    /// 4.7k — полоса прогресса (load-visible/load-progress/load-label)
    /// видна от старта батчей до их завершения: заказчик видит проценты.
    /// 4.7L — rayon-пул с числом потоков ИЗ НАСТРОЙКИ (threads): прежде
    /// par_iter брал ВСЕ логические процессоры (12) мимо бегунка —
    /// «жрал всё» вопреки выбору заказчика. Пул строится на каждый вызов
    /// (паттерн resize_ultra): настройка читается при старте батчей.
    fn load_thumbs_batched(
        photos: Vec<Photo>,
        thumbs: &Arc<FileSystemThumbnailProvider>,
        ui_weak: &slint::Weak<GalleryScreen>,
        gallery_gen: &Arc<AtomicU64>,
        status_prefix: String,
        threads: usize,
    ) {
        use rayon::prelude::*;
        const FIRST_BATCH: usize = 200;
        const BATCH: usize = 150;
        let my_gen = gallery_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let total = photos.len();
        let thumbs = thumbs.clone();
        let ui_weak = ui_weak.clone();
        let gallery_gen = gallery_gen.clone();
        // 4.7L — пул потоков батчей: ровно столько, сколько задано в настройках
        // (бегунок «Потоки для ускорения»), минимум 1. Не все логические ЦП.
        let threads = threads.max(1);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build();
        std::thread::spawn(move || {
            // 4.7L — диагностика: пул = настройка заказчика, видно в логе.
            log::info!("gallery: батчи стартуют, пул {threads} поток(ов), {total} файлов");
            // 4.7L-2c — длительность батчей прямо в строке завершения:
            // заказчику не приходится вычитать старт из финиша по логу.
            let batches_start = std::time::Instant::now();
            // 4.7k — полоса прогресса включается СРАЗУ, до первого батча:
            // заказчик видит «Загружаю миниатюры… 0%», а не пустое окно.
            if total > 0 {
                let ui_weak = ui_weak.clone();
                let gallery_gen = gallery_gen.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if gallery_gen.load(Ordering::SeqCst) != my_gen {
                        return;
                    }
                    if let Some(w) = ui_weak.upgrade() {
                        w.set_load_visible(true);
                        w.set_load_progress(0.0);
                        w.set_load_label("Загружаю миниатюры… 0%".into());
                    }
                });
            }
            // Первый батч 200 — сетка оживает сразу; остальные по 150.
            // ВАЖНО: срез [..200] даёт РОВНО один кусок (chunks не выйдет за
            // границу среза) — иначе фото 200+ попали бы в модель дважды.
            let rest_start = FIRST_BATCH.min(total);
            let mut done = 0usize;
            // 4.7k — видео, получившие заглушку (глобальные индексы):
            // их настоящие кадры построит видео-проход после батчей.
            let mut pending_videos: Vec<usize> = Vec::new();
            // 4.7L — диагностика прогрева кэша (видно в логе после батчей):
            // из кэша / декодировано заново / видео-заглушек / битых.
            let stat_cached = std::sync::atomic::AtomicUsize::new(0);
            let stat_decoded = std::sync::atomic::AtomicUsize::new(0);
            let stat_video = std::sync::atomic::AtomicUsize::new(0);
            let stat_broken = std::sync::atomic::AtomicUsize::new(0);
            // 4.7L-2-diag — ЧЕСТНАЯ классификация провалившихся декодов ПО
            // СИГНАТУРЕ (не по расширению): расширение часто врёт (.jpg с
            // webp внутри = ложный «битый»). Ярлык — не приговор: webp/tiff/
            // raw/avif/… — ЦЕЛЫЕ файлы неподдержанных форматов, кандидаты в
            // будущую стадию «доп. форматы»; «неизвестно» — реально битые.
            // Mutex<BTreeMap> — порядок ключей стабилен, лог читаем.
            let stat_sniffed: std::sync::Mutex<std::collections::BTreeMap<&'static str, usize>> =
                std::sync::Mutex::new(std::collections::BTreeMap::new());
            for (batch_i, chunk) in photos[..rest_start]
                .chunks(FIRST_BATCH)
                .chain(photos[rest_start..].chunks(BATCH))
                .enumerate()
            {
                let chunk_start = done;
                // Миниатюры (чистый RGBA, Send) — строим в фоне; rayon
                // распараллеливает чтение тёплого кэша (10k PNG).
                // 4.7k — БЫСТРЫЙ ПУТЬ: cached_thumbnail() читает ТОЛЬКО
                // PNG-кэш; видео с холодным кэшем получает мгновенную
                // заглушку «play» (MF-декод в батче ЗАПРЕЩЁН — он держал
                // первый показ десятки секунд); фото с холодным кэшем
                // декодируется честно (thumbnail_strict) с записью кэша.
                // Провал декода фото = битый (крест 4.7h).
                // 4.7L — сборка ОДНОЙ миниатюры (чистая функция от фото):
                // быстрый путь кэша → видео-заглушка → честный декод фото.
                let build =
                    |photo: &Photo,
                     in_chunk: usize|
                     -> (crate::core::models::Thumbnail, bool, Option<usize>) {
                        if let Some(t) = thumbs.cached_thumbnail(photo) {
                            stat_cached.fetch_add(1, Ordering::Relaxed);
                            return (t, false, None);
                        }
                        if crate::media::is_video(&photo.path) {
                            stat_video.fetch_add(1, Ordering::Relaxed);
                            return (
                                video_placeholder_for(&photo.path),
                                false,
                                Some(chunk_start + in_chunk),
                            );
                        }
                        match thumbs.thumbnail_strict(photo) {
                            Ok(t) => {
                                stat_decoded.fetch_add(1, Ordering::Relaxed);
                                (t, false, None)
                            }
                            Err(_) => {
                                stat_broken.fetch_add(1, Ordering::Relaxed);
                                // 4.7L-2-diag — провал декода: читаем 16 байт
                                // и классифицируем по сигнатуре. Один файл =
                                // один инкремент; мьютекс короткоживущий.
                                let label = crate::media::sniff_format_label(&photo.path);
                                *lock_or_recover(&stat_sniffed).entry(label).or_insert(0) += 1;
                                (placeholder_for(&photo.path), true, None)
                            }
                        }
                    };
                // 4.7L — параллельная сборка батча ВНУТРИ пула с числом
                // потоков из настройки (install): par_iter не выпадает в
                // глобальный rayon (все 12 логических ЦП). Пул не собрался
                // (экзотика) → fallback в глобальный пул.
                let results: Vec<(crate::core::models::Thumbnail, bool, Option<usize>)> =
                    match &pool {
                        Ok(p) => p.install(|| {
                            chunk
                                .par_iter()
                                .enumerate()
                                .map(|(in_chunk, photo)| build(photo, in_chunk))
                                .collect()
                        }),
                        Err(_) => chunk
                            .par_iter()
                            .enumerate()
                            .map(|(in_chunk, photo)| build(photo, in_chunk))
                            .collect(),
                    };
                done += chunk.len();
                // 4.7k — вытаскиваем видео-заглушки в очередь видео-прохода
                // (по ссылке: results ещё нужен closure ниже для карточек).
                for (_t, _broken, pending) in &results {
                    if let Some(idx) = pending {
                        pending_videos.push(*idx);
                    }
                }
                let is_first = batch_i == 0;
                let prefix = status_prefix.clone();
                let ui_weak = ui_weak.clone();
                let gallery_gen = gallery_gen.clone();
                // 4.7k — прогресс для полосы (считаем здесь, в фоне).
                let progress = done as f32 / total.max(1) as f32;
                let percent = (done * 100 / total.max(1)) as i32;
                let _ = slint::invoke_from_event_loop(move || {
                    // Открыли другой проект/папку — батчи старого отменяем.
                    if gallery_gen.load(Ordering::SeqCst) != my_gen {
                        return;
                    }
                    if let Some(w) = ui_weak.upgrade() {
                        // ThumbItem (не-Send) строим ЗДЕСЬ, в UI-потоке.
                        let items: Vec<ThumbItem> = results
                            .into_iter()
                            .map(|(t, broken, _)| thumb_item_from(t, broken))
                            .collect();
                        use slint::Model;
                        // 4.7e — первый батч: полная модель = срез,
                        // отображаемая = отфильтрованная.
                        if is_first {
                            w.set_full_thumbnails(slint::ModelRc::new(slint::VecModel::from(
                                items.clone(),
                            )));
                            let filtered: Vec<ThumbItem> = items
                                .into_iter()
                                .filter(|it| {
                                    passes_filter(&w, it.source_path.as_ref(), it.is_broken)
                                })
                                .collect();
                            w.set_thumbnails(slint::ModelRc::new(slint::VecModel::from(filtered)));
                        } else {
                            // 4.7e — дописываем в ПОЛНУЮ; в отображаемую —
                            // только прошедшие фильтр (скролл не сбрасывается).
                            if let Some(full_model) = w
                                .get_full_thumbnails()
                                .as_any()
                                .downcast_ref::<slint::VecModel<ThumbItem>>()
                            {
                                for it in &items {
                                    full_model.push(it.clone());
                                }
                            }
                            if let Some(model) = w
                                .get_thumbnails()
                                .as_any()
                                .downcast_ref::<slint::VecModel<ThumbItem>>()
                            {
                                for it in items {
                                    if passes_filter(&w, it.source_path.as_ref(), it.is_broken) {
                                        model.push(it);
                                    }
                                }
                            }
                        }
                        w.set_status_text(format!("{prefix} {done} (из {total})").into());
                        // 4.7k — полоса прогресса двигается на каждом батче.
                        w.set_load_progress(progress);
                        w.set_load_label(format!("Загружаю миниатюры… {percent}%").into());
                    }
                });
                // Пауза между батчами: UI успевает отрисовать кадр.
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            log::info!(
                "gallery: батчи миниатюр завершены ({total}) за {:.1} сек",
                batches_start.elapsed().as_secs_f32()
            );
            // 4.7L — диагностика прогрева кэша: тёплый кэш = почти всё из
            // PNG; холодный = много декода (видно, почему открытие медленное).
            log::info!(
                "gallery: кэш: из PNG={}, декодировано={}, видео-заглушек={}, битых={}",
                stat_cached.load(Ordering::Relaxed),
                stat_decoded.load(Ordering::Relaxed),
                stat_video.load(Ordering::Relaxed),
                stat_broken.load(Ordering::Relaxed)
            );
            // 4.7L-2-diag — сводка «битых» ПО СИГНАТУРЕ: видно, что это —
            // webp с чужим расширением (чинится декодом по сигнатуре),
            // видео-контейнер (путь MF) или tiff/raw/avif (кандидаты в
            // «доп. форматы»). Только «неизвестно» = реально повреждённые.
            {
                let sniffed = lock_or_recover(&stat_sniffed);
                if !sniffed.is_empty() {
                    let parts: Vec<String> = sniffed
                        .iter()
                        .map(|(label, n)| format!("{label}={n}"))
                        .collect();
                    log::info!(
                        "gallery: провалы декода по сигнатуре — {}",
                        parts.join(", ")
                    );
                }
            }
            // 4.7k — батчи закончились: полосу прогресса прячем (только если
            // мы всё ещё актуальное поколение — иначе погасим чужую полосу).
            {
                let ui_weak = ui_weak.clone();
                let gallery_gen = gallery_gen.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if gallery_gen.load(Ordering::SeqCst) != my_gen {
                        return;
                    }
                    if let Some(w) = ui_weak.upgrade() {
                        w.set_load_visible(false);
                    }
                });
            }
            // 4.7k — ВИДЕО-ПРОХОД: настоящие кадры для заглушек «play».
            // Запускается ТОЛЬКО после батчей (сетка уже показана): MF-декод
            // + запись в PNG-кэш (thumbnail_strict) — следующий запуск
            // берёт кадр из кэша мгновенно, как у фото. Прежний проход
            // 4.7g не писал кэш и передекодировал всё на каждом запуске.
            if !pending_videos.is_empty() {
                let count = pending_videos.len();
                log::info!("gallery: видео-проход — {count} файлов");
                for (n, idx) in pending_videos.into_iter().enumerate() {
                    // Открыли другой проект/папку — проход отменяется.
                    if gallery_gen.load(Ordering::SeqCst) != my_gen {
                        return;
                    }
                    let photo = &photos[idx];
                    let t = match thumbs.thumbnail_strict(photo) {
                        Ok(t) => t,
                        Err(e) => {
                            log::warn!(
                                "video: кадр не декодировался «{}»: {e}",
                                photo.path.display()
                            );
                            continue; // заглушка «play» остаётся в сетке
                        }
                    };
                    let ui_weak = ui_weak.clone();
                    let gallery_gen = gallery_gen.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if gallery_gen.load(Ordering::SeqCst) != my_gen {
                            return;
                        }
                        let Some(w) = ui_weak.upgrade() else { return };
                        let item = thumb_item_from(t, false);
                        use slint::Model;
                        // Полная модель: батчи писали строки по порядку —
                        // индекс фото совпадает с номером строки.
                        if let Some(full) = w
                            .get_full_thumbnails()
                            .as_any()
                            .downcast_ref::<slint::VecModel<ThumbItem>>()
                        {
                            if idx < full.row_count() {
                                full.set_row_data(idx, item.clone());
                            }
                        }
                        // Отображаемая (отфильтрованная): ищем строку по пути.
                        if let Some(model) = w
                            .get_thumbnails()
                            .as_any()
                            .downcast_ref::<slint::VecModel<ThumbItem>>()
                        {
                            for row in 0..model.row_count() {
                                let hit = model
                                    .row_data(row)
                                    .map(|it| it.source_path == item.source_path)
                                    .unwrap_or(false);
                                if hit {
                                    model.set_row_data(row, item.clone());
                                    break;
                                }
                            }
                        }
                        w.set_status_text(format!("Видео-кадры: {} из {count}", n + 1).into());
                    });
                }
                log::info!("gallery: видео-кадры готовы ({count})");
            }
        });
    }

    /// 4.7k — собрать Thumbnail из сырых RGBA-данных заглушки (DRY: битые
    /// и видео-заглушки отличаются только картинкой).
    fn thumb_from_parts(
        path: &std::path::Path,
        parts: (Vec<u8>, u32, u32),
    ) -> crate::core::models::Thumbnail {
        let (data, w, h) = parts;
        crate::core::models::Thumbnail {
            source_path: path.to_path_buf(),
            width: w,
            height: h,
            data,
        }
    }

    /// 4.7g — заглушка для фото, чья миниатюра не построилась (битый файл):
    /// файл не теряется из галереи. 4.7h — теперь это КРЕСТ (битое),
    /// а не видео-треугольник: по значку видно, что файл сломан.
    fn placeholder_for(path: &std::path::Path) -> crate::core::models::Thumbnail {
        thumb_from_parts(path, crate::media::broken_placeholder())
    }

    /// 4.7k — заглушка «play» для видео с холодным кэшем: карточка видна
    /// мгновенно, настоящий кадр принесёт видео-проход (и запишет кэш).
    fn video_placeholder_for(path: &std::path::Path) -> crate::core::models::Thumbnail {
        thumb_from_parts(path, crate::media::video_placeholder())
    }

    // 4.7i — replace_thumb_by_path удалён вместе с «видео-проходом» 4.7g:
    // видео теперь строится и кэшируется в общих батчах миниатюр.

    /// 4.7L — параметры скана для [`scan_and_show`]: режим рекурсии и
    /// число потоков пула батчей (настройка заказчика). Структура вместо
    /// россыпи скаляров — clippy too_many_arguments, читаемость.
    struct ScanOpts {
        recursive: bool,
        threads: usize,
    }

    /// Запускает выбор папки + скан + генерацию миниатюр в фоновом потоке.
    /// 4.7 — после успешного скана сохраняет сессию (recent) в хранилище:
    /// при следующем входе папка откроется мгновенно, без пересканирования.
    fn scan_and_show(
        scanner: Arc<FileSystemScanner>,
        thumbs: Arc<FileSystemThumbnailProvider>,
        store: Arc<JsonSessionStore>,
        ui_weak: slint::Weak<GalleryScreen>,
        photos: Arc<Mutex<Vec<Photo>>>,
        gallery_gen: Arc<AtomicU64>,
        opts: ScanOpts,
    ) {
        let recursive = opts.recursive;
        let threads = opts.threads;
        log::info!("scan_and_show: старт (recursive={recursive})");
        if let Some(w) = ui_weak.upgrade() {
            w.set_scanning(true);
            w.set_error_text("".into());
            w.set_show_start(false); // выбрали папку — уходим с экрана «Старт»
        }
        std::thread::spawn(move || {
            let folder = rfd::FileDialog::new()
                .set_title("Выберите папку с фотографиями")
                .pick_folder();

            // 4.4b — миниатюры больше НЕ строим всем списком: скан возвращает
            // только фото (метаданные), миниатюры пойдут порциями (см. ниже).
            let result: Result<(Vec<Photo>, std::path::PathBuf, String), String> = (|| {
                let folder = folder.ok_or("Папка не выбрана")?;
                log::info!("scan_and_show: выбрана папка «{}»", folder.display());
                let mode_str = if recursive { "recursive" } else { "flat" };
                let mode = if recursive {
                    ScanMode::FolderRecursive(folder.clone())
                } else {
                    ScanMode::SingleFolder(folder.clone())
                };
                let photos = scanner
                    .scan(&mode)
                    .map_err(|e| format!("Ошибка скана: {e}"))?;
                Ok((photos, folder, mode_str.to_string()))
            })();

            let ui_weak = ui_weak.clone();
            let photos_for_store = photos.clone();
            let store_for_save = store.clone();
            let thumbs_for_refresh = thumbs.clone();
            let gallery_gen_scan = gallery_gen.clone();
            let thumbs_scan = thumbs.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = ui_weak.upgrade() {
                    w.set_scanning(false);
                    match result {
                        Ok((scanned_photos, folder, mode_str)) => {
                            let count = scanned_photos.len();
                            // Сохраняем пути оригиналов для viewer.
                            *lock_or_recover(&photos_for_store) = scanned_photos.clone();
                            // 4.7 — сохраняем сессию (upsert по папке+режиму):
                            // уже существующий проект сохраняет имя и флаг.
                            let existing = store_for_save
                                .find_by_folder(&folder, &mode_str)
                                .ok()
                                .flatten();
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            let session = match &existing {
                                Some(prev) => Session {
                                    id: prev.id.clone(),
                                    name: prev.name.clone(),
                                    is_project: prev.is_project,
                                    // 4.4a — настройка листания проекта переживает
                                    // перескан (per-project, не сбрасывается).
                                    nav_mode: prev.nav_mode.clone(),
                                    fingerprint: fingerprint_of(&scanned_photos),
                                    photos: scanned_photos.clone(),
                                    last_opened: now,
                                    folder: folder.clone(),
                                    mode: mode_str.clone(),
                                },
                                None => {
                                    let name = folder
                                        .file_name()
                                        .map(|n| n.to_string_lossy().to_string())
                                        .unwrap_or_else(|| folder.to_string_lossy().to_string());
                                    Session {
                                        // id = хеш от (путь+режим) — стабилен между запусками.
                                        id: fingerprint_of(&[Photo {
                                            path: folder.clone(),
                                            file_name: name.clone(),
                                            size_bytes: 0,
                                            modified: 0,
                                        }]),
                                        name,
                                        folder: folder.clone(),
                                        mode: mode_str.clone(),
                                        fingerprint: fingerprint_of(&scanned_photos),
                                        photos: scanned_photos.clone(),
                                        last_opened: now,
                                        is_project: false,
                                        // 4.4a — новый проект: "" = edge (до края).
                                        nav_mode: String::new(),
                                    }
                                }
                            };
                            if let Err(e) = store_for_save.save(&session) {
                                log::error!("sessions: не удалось сохранить сессию: {e}");
                            }
                            // 4.7g — имя нового проекта сразу в верхнюю панель.
                            if let Some(w) = ui_weak.upgrade() {
                                w.set_current_session_id(session.id.clone().into());
                                w.set_current_project_name(session.name.clone().into());
                            }
                            refresh_session_list(&store_for_save, &thumbs_for_refresh, &ui_weak);
                            // 4.4b — порционные миниатюры: первый батч сразу,
                            // остальное батчами по 150 в фоне (см. функцию).
                            // 4.7L — пул потоков батчей = настройка заказчика
                            // (параметр threads, передан из колбэка выбора папки).
                            let prefix = format!("Найдено фото: {count}");
                            load_thumbs_batched(
                                scanned_photos,
                                &thumbs_scan,
                                &ui_weak,
                                &gallery_gen_scan,
                                prefix,
                                threads,
                            );
                        }
                        Err(e) => {
                            w.set_error_text(e.into());
                            w.set_status_text("Готово".into());
                        }
                    }
                }
            });
        });
    }

    // Колбэк «Выбрать папку» (без подпапок).
    {
        let scanner = scanner.clone();
        let thumbs = thumbs.clone();
        let store = store.clone();
        let ui_weak = ui.as_weak();
        let photos = photos.clone();
        let gallery_gen = gallery_gen.clone();
        // 4.7L — свой клон настроек для этого замыкания (threads пула батчей).
        let global_settings = global_settings.clone();
        ui.on_pick_folder_flat(move || {
            // 4.7L — пул потоков батчей = настройка заказчика (threads).
            let threads = global_settings.threads.load(Ordering::Relaxed);
            scan_and_show(
                scanner.clone(),
                thumbs.clone(),
                store.clone(),
                ui_weak.clone(),
                photos.clone(),
                gallery_gen.clone(),
                ScanOpts {
                    recursive: false,
                    threads,
                },
            );
        });
    }
    // Колбэк «Папка с подпапками».
    {
        let scanner = scanner.clone();
        let thumbs = thumbs.clone();
        let store = store.clone();
        let ui_weak = ui.as_weak();
        let photos = photos.clone();
        let gallery_gen = gallery_gen.clone();
        // 4.7L — свой клон настроек для этого замыкания (threads пула батчей).
        let global_settings = global_settings.clone();
        ui.on_pick_folder_recursive(move || {
            // 4.7L — пул потоков батчей = настройка заказчика (threads).
            let threads = global_settings.threads.load(Ordering::Relaxed);
            scan_and_show(
                scanner.clone(),
                thumbs.clone(),
                store.clone(),
                ui_weak.clone(),
                photos.clone(),
                gallery_gen.clone(),
                ScanOpts {
                    recursive: true,
                    threads,
                },
            );
        });
    }
    // 4.7 — открыть сессию по id (мгновенно, из хранилища).
    // 4.7k — показ СТРОГО из кэша: автоперескан папки (fingerprint-сверка
    // 4.7d) УДАЛЁН по решению заказчика — кэш существует ровно для того,
    // чтобы НЕ сканировать диск при каждом открытии. Папка обновляется
    // ТОЛЬКО кнопкой «🔄 Пересканировать» (явное действие пользователя).
    {
        let store = store.clone();
        let thumbs = thumbs.clone();
        let ui_weak = ui.as_weak();
        let photos = photos.clone();
        // 4.7L — свой клон настроек для этого замыкания (threads пула батчей).
        let global_settings = global_settings.clone();
        let viewer_ctx = viewer_ctx.clone();
        let gallery_gen = gallery_gen.clone();
        ui.on_open_session(move |id| {
            log::info!("sessions: открыть сессию id={id}");
            let session = match store.load(&id) {
                Ok(s) => s,
                Err(e) => {
                    log::error!("sessions: не удалось загрузить: {e}");
                    if let Some(w) = ui_weak.upgrade() {
                        w.set_error_text(format!("Сессия не открылась: {e}").into());
                    }
                    return;
                }
            };
            // 4.4a — МГНОВЕННЫЙ показ без фриза: в UI-потоке только дешёвые
            // операции (JSON уже прочитан, список путей склонирован). Тяжёлое —
            // миниатюры всех фото (у заказчика 10653 шт.), сохранение сессии
            // и проверка fingerprint — уходит в ОДИН фоновый поток со строгим
            // порядком: сначала миниатюры на экран, потом проверка папки.
            // Раньше thumbnails() звался синхронно в UI-потоке → окно
            // «зависало» на 10-60 секунд на больших проектах.
            let session_photos = session.photos.clone();
            *lock_or_recover(&photos) = session_photos;
            // 4.4a — режим листания проекта: в контекст вьюера и панель ⚙.
            // parse() — трейт FromStr; пустая строка/мусор → Edge (по умолчанию).
            // 4.4c — set_nav строит перемешанный список, если режим random.
            let nav: NavMode = session.nav_mode.parse().unwrap_or(NavMode::Edge);
            viewer_ctx.set_nav(nav);
            if let Some(w) = ui_weak.upgrade() {
                w.set_show_start(false);
                w.set_nav_mode(nav.as_str().into());
                // 4.7g — фиксируем открытый проект в верхней панели.
                w.set_current_session_id(session.id.clone().into());
                w.set_current_project_name(session.name.clone().into());
                w.set_status_text(format!("Открываю проект «{}»…", session.name).into());
            }
            // Обновляем last_opened (recent поднимается вверх списка).
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let mut updated = session.clone();
            updated.last_opened = now;

            // 4.4a — ФОНОВЫЙ поток: миниатюры → сохранение.
            // 4.7k — шаг «fingerprint-сверка» удалён (см. комментарий выше).
            let store_bg = store.clone();
            let thumbs_bg = thumbs.clone();
            // 4.7L — настройка потоков для пула батчей.
            let settings_bg = global_settings.clone();
            let ui_weak_bg = ui_weak.clone();
            let gallery_gen_bg = gallery_gen.clone();
            let session_bg = updated.clone();
            std::thread::spawn(move || {
                // 1) 4.4b — порционные миниатюры: первый батч (200) оживляет
                // сетку сразу, остальные добавляются батчами по 150 в фоне —
                // UI-поток получает маленькие порции вместо одного куска на
                // 10k карточек (раньше «тупило» 30-60 сек даже из тёплого кэша:
                // 10k PNG декодировались + 10k карточек создавались разом).
                // 4.7L — пул потоков батчей = настройка заказчика (threads).
                let prefix = format!("Проект «{}»: фото", session_bg.name);
                let threads = settings_bg.threads.load(Ordering::Relaxed);
                load_thumbs_batched(
                    session_bg.photos.clone(),
                    &thumbs_bg,
                    &ui_weak_bg,
                    &gallery_gen_bg,
                    prefix,
                    threads,
                );
                // 2) Сохраняем last_opened (диск I/O — в фоне, не в UI).
                if let Err(e) = store_bg.save(&session_bg) {
                    log::error!("sessions: не удалось обновить last_opened: {e}");
                }
                // Стартовый экран обновится с новым порядком recent.
                {
                    let store_r = store_bg.clone();
                    let thumbs_r = thumbs_bg.clone();
                    let ui_weak_r = ui_weak_bg.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        refresh_session_list(&store_r, &thumbs_r, &ui_weak_r);
                    });
                }
            });
        });
    }
    // 4.7 — закрыть экран «Старт».
    {
        let ui_weak = ui.as_weak();
        ui.on_close_start(move || {
            if let Some(w) = ui_weak.upgrade() {
                w.set_show_start(false);
            }
        });
    }
    // 4.7e — переименовать проект: открываем Slint-диалог (id запоминаем).
    {
        let store = store.clone();
        let ui_weak = ui.as_weak();
        ui.on_rename_session(move |id| {
            // Текущее имя берём из хранилища (надёжнее, чем из UI-модели).
            let current_name = store.load(&id).map(|s| s.name).unwrap_or_default();
            if let Some(w) = ui_weak.upgrade() {
                w.set_rename_text(current_name.into());
                w.set_rename_id(id);
                w.set_rename_visible(true);
            }
        });
    }
    // 4.7e — подтвердить переименование: имя из диалога, сессия = проект.
    {
        let store = store.clone();
        let thumbs = thumbs.clone();
        let ui_weak = ui.as_weak();
        ui.on_rename_confirm(move || {
            let (id, name) = {
                let Some(w) = ui_weak.upgrade() else { return };
                (w.get_rename_id(), w.get_rename_text())
            };
            if name.trim().is_empty() {
                return; // пустое имя не сохраняем
            }
            let mut session = match store.load(&id) {
                Ok(s) => s,
                Err(e) => {
                    log::error!("sessions: rename — не найдена: {e}");
                    return;
                }
            };
            session.name = name.trim().to_string();
            session.is_project = true; // переименование = стал именованным проектом
            if let Err(e) = store.save(&session) {
                log::error!("sessions: rename — не удалось сохранить: {e}");
            }
            if let Some(w) = ui_weak.upgrade() {
                w.set_rename_visible(false);
                // 4.7g — если переименовали ОТКРЫТЫЙ проект, обновляем панель.
                if w.get_current_session_id() == id {
                    w.set_current_project_name(session.name.clone().into());
                }
            }
            refresh_session_list(&store, &thumbs, &ui_weak);
        });
    }
    // 4.7e — отменить переименование.
    {
        let ui_weak = ui.as_weak();
        ui.on_rename_cancel(move || {
            if let Some(w) = ui_weak.upgrade() {
                w.set_rename_visible(false);
            }
        });
    }
    // 4.7e — удалить сессию.
    {
        let store = store.clone();
        let thumbs = thumbs.clone();
        let ui_weak = ui.as_weak();
        ui.on_delete_session(move |id| {
            if let Err(e) = store.delete(&id) {
                log::error!("sessions: delete — не удалось: {e}");
            }
            refresh_session_list(&store, &thumbs, &ui_weak);
        });
    }
    // 4.7g — «← Проекты»: вернуться на стартовый экран из открытого проекта.
    {
        let ui_weak = ui.as_weak();
        ui.on_show_projects(move || {
            if let Some(w) = ui_weak.upgrade() {
                w.set_show_start(true);
                // 4.7k — уходим на стартовый экран: полосу загрузки гасим
                // (иначе она висела бы поверх галереи до конца батчей).
                w.set_load_visible(false);
            }
        });
    }
    // --- Этап 2 — колбэки экрана «Избранное» ---

    // «♥ Избранное» (кнопка на стартовом экране): показать экран.
    // Сетка строится из персистентного хранилища при каждом открытии —
    // актуальна после ♥-переключений в просмотрщике и после prune.
    {
        let ui_weak = ui.as_weak();
        let favorites = favorites_store.clone();
        let thumbs = thumbs.clone();
        ui.on_show_favorites(move || {
            log::info!("favorites: открыть экран избранного");
            if let Some(w) = ui_weak.upgrade() {
                w.set_favorites_prune_label("".into());
                w.set_favorites_mode(true);
            }
            refresh_favorites_list(&favorites, &thumbs, &ui_weak);
        });
    }
    // «← Назад»: вернуться на стартовый экран (оттуда пришли).
    {
        let ui_weak = ui.as_weak();
        ui.on_close_favorites(move || {
            if let Some(w) = ui_weak.upgrade() {
                w.set_favorites_mode(false);
                w.set_show_start(true);
            }
        });
    }
    // «🧹 Удалить отсутствующие» — ручная команда prune_missing:
    // чистит записи, чьи файлы больше не на диске, и возвращает число
    // удалённых (подпись на кнопке). Недоступные НЕ удаляются сами —
    // только этим явным действием (требование заказчика).
    {
        let ui_weak = ui.as_weak();
        let favorites = favorites_store.clone();
        let thumbs = thumbs.clone();
        ui.on_favorites_prune(move || {
            match favorites.prune_missing() {
                Ok(removed) => {
                    log::info!("favorites: prune — удалено {removed} отсутствующих");
                    if let Some(w) = ui_weak.upgrade() {
                        w.set_favorites_prune_label(
                            if removed == 0 {
                                "Нечего удалять".to_string()
                            } else {
                                format!("Удалено: {removed}")
                            }
                            .into(),
                        );
                    }
                }
                Err(e) => {
                    log::error!("favorites: prune не удался: {e}");
                    if let Some(w) = ui_weak.upgrade() {
                        w.set_favorites_prune_label("Ошибка удаления (см. лог)".into());
                    }
                }
            }
            refresh_favorites_list(&favorites, &thumbs, &ui_weak);
        });
    }
    // «▶ Слайдшоу» по избранному: просмотрщик на списке избранного
    // (с первого фото) + автозапуск слайдшоу с него. Источник «только ♥»
    // не нужен — весь список уже избранное.
    {
        let ctx = viewer_ctx.clone();
        let favorites = favorites_store.clone();
        ui.on_favorites_slideshow(move || {
            log::info!("favorites: слайдшоу по избранному");
            if !open_favorites_viewer(&ctx, &favorites, None) {
                log::warn!("favorites: слайдшоу нечего показывать (пусто/недоступно)");
                return;
            }
            // Автозапуск слайдшоу с первого элемента (тот же путь, что и
            // кнопка «▶ Слайдшоу» в просмотрщике).
            let count = lock_or_recover(&ctx.photos).len() as i32;
            let cur = ctx
                .ui_weak
                .upgrade()
                .map(|w| w.get_viewer_index())
                .unwrap_or(0);
            let skip = ctx.slideshow_skip_set();
            let started = ctx.slideshow.borrow_mut().start(count, cur, &skip);
            if !started {
                log::warn!("favorites: слайдшоу не запустилось (очередь пуста)");
                ctx.slideshow_sync_ui();
                return;
            }
            log::info!("favorites: слайдшоу запущено с index={cur} ({count} элементов)");
            ctx.slideshow_sync_ui();
            ctx.last_direction.store(1, Ordering::SeqCst);
            ctx.switch_to_photo(cur, 0, true);
            ctx.slideshow_after_switch(cur);
            ctx.slideshow_sync_timer();
        });
    }
    // 4.7e-fix3 — «🔄 Пересканировать»: свежий скан папки проекта с диска.
    // Кэш сессии мог быть записан СТАРОЙ версией (например, до поддержки
    // видео) — кнопка честно обновляет список и кэш, без удаления сессии.
    {
        let store = store.clone();
        let scanner = scanner.clone();
        let thumbs = thumbs.clone();
        let ui_weak = ui.as_weak();
        let photos = photos.clone();
        let gallery_gen = gallery_gen.clone();
        // 4.7L — свой клон настроек для этого замыкания (threads пула батчей):
        // move-замыкание захватило бы внешний Arc целиком, а он нужен ниже.
        let global_settings = global_settings.clone();
        ui.on_rescan_project(move || {
            // id открытого проекта; пустой = галерея из диалога, не сессия.
            let id: String = ui_weak
                .upgrade()
                .map(|w| w.get_current_session_id().to_string())
                .unwrap_or_default();
            if id.is_empty() {
                log::warn!("rescan: проект не открыт — нечего пересканировать");
                return;
            }
            let session = match store.load(&id) {
                Ok(s) => s,
                Err(e) => {
                    log::error!("rescan: сессия не читается: {e}");
                    return;
                }
            };
            log::info!(
                "rescan: пересканирую «{}» ({})",
                session.name,
                session.folder.display()
            );
            if let Some(w) = ui_weak.upgrade() {
                w.set_status_text("Пересканирую папку…".into());
            }
            let store_bg = store.clone();
            let scanner_bg = scanner.clone();
            // 4.7L — настройка потоков для пула батчей.
            let settings_bg = global_settings.clone();
            let thumbs_bg = thumbs.clone();
            let ui_weak_bg = ui_weak.clone();
            let photos_bg = photos.clone();
            let gallery_gen_bg = gallery_gen.clone();
            std::thread::spawn(move || {
                // Свежий скан в режиме сессии.
                let mode = if session.mode == "recursive" {
                    ScanMode::FolderRecursive(session.folder.clone())
                } else {
                    ScanMode::SingleFolder(session.folder.clone())
                };
                let fresh = match scanner_bg.scan(&mode) {
                    Ok(p) => p,
                    Err(e) => {
                        log::error!("rescan: скан не удался: {e}");
                        if let Some(w) = ui_weak_bg.upgrade() {
                            w.set_status_text("Пересканирование не удалось".into());
                        }
                        return;
                    }
                };
                let fresh_fp = fingerprint_of(&fresh);
                log::info!(
                    "rescan: найдено {} файлов (было {})",
                    fresh.len(),
                    session.photos.len()
                );
                // Обновляем сессию: новый список + fingerprint.
                let mut updated = session.clone();
                updated.photos = fresh.clone();
                updated.fingerprint = fresh_fp;
                if let Err(e) = store_bg.save(&updated) {
                    log::error!("rescan: не удалось сохранить сессию: {e}");
                }
                // Показ: список для viewer сразу, миниатюры порционно.
                *lock_or_recover(&photos_bg) = fresh.clone();
                let _ = slint::invoke_from_event_loop({
                    let ui_weak_bg = ui_weak_bg.clone();
                    let name = updated.name.clone();
                    move || {
                        if let Some(w) = ui_weak_bg.upgrade() {
                            w.set_status_text(
                                format!("Проект «{name}»: пересканировано, фото").into(),
                            );
                        }
                    }
                });
                let prefix = format!("Проект «{}»: пересканировано, фото", updated.name);
                // 4.7L — пул потоков батчей = настройка заказчика (threads).
                let threads = settings_bg.threads.load(Ordering::Relaxed);
                load_thumbs_batched(
                    fresh,
                    &thumbs_bg,
                    &ui_weak_bg,
                    &gallery_gen_bg,
                    prefix,
                    threads,
                );
            });
        });
    }
    // 4.7g — открыть панель настроек проекта (каркас под 4.4).
    {
        let ui_weak = ui.as_weak();
        ui.on_open_settings(move || {
            if let Some(w) = ui_weak.upgrade() {
                w.set_settings_visible(true);
            }
        });
    }
    // 4.7g — закрыть панель настроек.
    {
        let ui_weak = ui.as_weak();
        ui.on_close_settings(move || {
            if let Some(w) = ui_weak.upgrade() {
                w.set_settings_visible(false);
            }
        });
    }
    // 4.7e — галочка фильтра сменилась: пересобрать отображаемую модель
    // из полной по активным расширениям (мгновенно, миниатюры не трогаем).
    // 4.7j — заодно пересобрать filtered_out: навигация листает ТОЛЬКО
    // по видимым (отфильтровал видео → стрелки ходят строго по видео).
    {
        let ui_weak = ui.as_weak();
        let ctx = viewer_ctx.clone();
        let photos_rc = photos.clone();
        ui.on_filter_changed(move || {
            if let Some(w) = ui_weak.upgrade() {
                rebuild_filtered_thumbnails(&w);
                // Скрытые фильтром индексы = все фото, чей путь НЕ прошёл
                // passes_filter (битые — отдельный набор broken).
                let mut hidden = std::collections::HashSet::new();
                {
                    let p = lock_or_recover(&photos_rc);
                    for (i, ph) in p.iter().enumerate() {
                        if !passes_filter(&w, &ph.path.to_string_lossy(), false) {
                            hidden.insert(i as i32);
                        }
                    }
                }
                *ctx.filtered_out.borrow_mut() = hidden;
            }
        });
    }
    // 4.7e — «Все»/«Ничего»: выставить все галочки и пересобрать модель.
    {
        let ui_weak = ui.as_weak();
        ui.on_filter_set_all(move |on| {
            if let Some(w) = ui_weak.upgrade() {
                w.set_filter_jpg(on);
                w.set_filter_png(on);
                w.set_filter_gif(on);
                w.set_filter_bmp(on);
                w.set_filter_webp(on);
                w.set_filter_mp4(on);
                w.set_filter_webm(on);
                w.set_filter_mov(on);
                w.set_filter_mkv(on);
                w.set_filter_avi(on);
                rebuild_filtered_thumbnails(&w);
            }
        });
    }
    // 4.4a — сменить режим листания проекта (edge/cycle/random) из панели ⚙.
    // Обновляем: контекст вьюера (листание сразу в новом режиме), property UI
    // (подсветка переключателя) и сессию в хранилище (переживает перезапуск).
    {
        let store = store.clone();
        let ui_weak = ui.as_weak();
        let viewer_ctx = viewer_ctx.clone();
        ui.on_set_nav_mode(move |mode| {
            let nav: NavMode = mode.parse().unwrap_or(NavMode::Edge);
            log::info!("settings: режим листания → {}", nav.as_str());
            // 4.4c — set_nav строит перемешанный список при включении random
            // (и сбрасывает при выключении).
            viewer_ctx.set_nav(nav);
            if let Some(w) = ui_weak.upgrade() {
                w.set_nav_mode(nav.as_str().into());
            }
            // Сохраняем в сессию, если открыт проект (id непустой).
            let id: String = ui_weak
                .upgrade()
                .map(|w| w.get_current_session_id().to_string())
                .unwrap_or_default();
            if id.is_empty() {
                return; // галерея открыта из диалога, не сессия — сохранять некуда
            }
            match store.load(&id) {
                Ok(mut s) => {
                    s.nav_mode = nav.as_str().to_string();
                    if let Err(e) = store.save(&s) {
                        log::error!("settings: не удалось сохранить nav_mode: {e}");
                    }
                }
                Err(e) => log::error!("settings: сессия {id} не читается: {e}"),
            }
        });
    }
    // 4.6c — инициализация панели настроек из глобальных настроек:
    // галка + бегунок ядер + максимум бегунка; 4.6c-fix3 — вкладка
    // по умолчанию (0 = «Листание») и галка «Детальная статистика».
    {
        let ui_weak = ui.as_weak();
        let (on, threads) = global_settings.snapshot();
        let max_threads = std::thread::available_parallelism()
            .map(|n| n.get() as i32)
            .unwrap_or(1);
        if let Some(w) = ui_weak.upgrade() {
            w.set_ultra_speed(on);
            w.set_ultra_threads(threads as i32);
            w.set_ultra_threads_max(max_threads);
            w.set_settings_tab(0);
            // 4.8 — уровень логов из настроек (заменил галку «Детальная
            // статистика»); применяем к логгеру сразу.
            let log_level = global_settings.log_level.load(Ordering::Relaxed);
            crate::logging::set_level(log_level);
            w.set_log_level(log_level as i32);
            // 4.7a — «Зациклить анимацию» из глобальных настроек.
            w.set_loop_animation(global_settings.loop_animation_on());
        }
    }
    // 4.6c — галка «Ультра-скорость»: пишем в атомики (воркер применит к
    // СЛЕДУЮЩЕМУ кадру) и сохраняем на диск (переживает перезапуск).
    {
        let ui_weak = ui.as_weak();
        let settings = global_settings.clone();
        ui.on_set_ultra_speed(move |on| {
            log::info!("settings: Ультра-скорость → {on}");
            settings.ultra_speed.store(on, Ordering::Relaxed);
            crate::settings::store(&settings);
            if let Some(w) = ui_weak.upgrade() {
                w.set_ultra_speed(on);
            }
        });
    }
    // 4.6c — бегунок числа ядер: клампим 1..max, пишем в атомик,
    // сохраняем на диск. UI-подпись обновится сама через property.
    {
        let ui_weak = ui.as_weak();
        let settings = global_settings.clone();
        ui.on_set_ultra_threads(move |n| {
            let max = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1);
            let n = n.clamp(1, max as i32) as usize;
            log::info!("settings: ядер для Ультра-скорости → {n}");
            settings.threads.store(n, Ordering::Relaxed);
            crate::settings::store(&settings);
            if let Some(w) = ui_weak.upgrade() {
                w.set_ultra_threads(n as i32);
            }
        });
    }
    // 4.6c-fix3 — переключить вкладку настроек (0/1/2): чисто UI-дело,
    // клампим в диапазон и пишем property (хранилище не трогаем —
    // выбранная вкладка не должна переживать перезапуск, KISS).
    {
        let ui_weak = ui.as_weak();
        ui.on_set_settings_tab(move |tab| {
            let tab = tab.clamp(0, 2);
            if let Some(w) = ui_weak.upgrade() {
                w.set_settings_tab(tab);
            }
        });
    }
    // 4.8 — уровень подробности лога (3 таба вкладки «Отладка»):
    // пишем в атомик, применяем к логгеру СРАЗУ (set_level), сохраняем.
    {
        let ui_weak = ui.as_weak();
        let settings = global_settings.clone();
        ui.on_set_log_level(move |level| {
            let level = level.clamp(0, 2) as u8;
            log::info!("settings: уровень логов → {level}");
            settings.log_level.store(level, Ordering::Relaxed);
            crate::logging::set_level(level);
            crate::settings::store(&settings);
            if let Some(w) = ui_weak.upgrade() {
                w.set_log_level(level as i32);
            }
        });
    }
    // 4.7a/4.7d — зацикливание: тумблер 🔁 на панели анимации (переехал
    // из настроек). Пишем в атомик (аниматор читает на каждом проходе —
    // смена применяется к текущей анимации сразу) и сохраняем на диск.
    {
        let ui_weak = ui.as_weak();
        let settings = global_settings.clone();
        ui.on_set_loop_animation(move |on| {
            log::info!("anim: зацикливание → {on}");
            settings.loop_animation.store(on, Ordering::Relaxed);
            crate::settings::store(&settings);
            if let Some(w) = ui_weak.upgrade() {
                w.set_loop_animation(on);
            }
        });
    }
    // 4.7d — бегунок перемотки: кадр 0..total-1 → запрос аниматору.
    // Сверка с текущим кадром подавляет петлю «аниматор двигает слайдер
    // → changed → seek того же кадра» (безопасно, но лишний invoke).
    {
        let ctx = viewer_ctx.clone();
        ui.on_anim_seek(move |frame| {
            let frame = frame.max(0);
            if ctx.playback.current_frame() as i32 == frame {
                return; // слайдер уже на этом кадре (его двигает аниматор)
            }
            log::debug!("anim: перемотка → кадр {frame}");
            ctx.playback.request_seek(frame);
        });
    }
    // 4.7d — кнопка ⏸/▶: переключаем паузу и её отражение в UI.
    // 4.7d-fix — ▶ на АВТОПАУЗЕ конца прохода: перезапуск с кадра 0
    // (иначе «продолжить» с последнего кадра мгновенно упиралось в
    // конец и снова паузило — кнопка «не работала»).
    {
        let ctx = viewer_ctx.clone();
        ui.on_anim_toggle_pause(move || {
            let paused = !ctx.playback.is_paused();
            log::info!("anim: пауза → {paused}");
            // Снимаем паузу, стоя на последнем кадре — честный
            // перезапуск с начала.
            if !paused {
                let total = ctx.playback.total();
                if total > 0 && ctx.playback.current_frame() + 1 >= total {
                    ctx.playback.request_seek(0);
                }
            }
            ctx.playback.set_paused(paused);
            if let Some(w) = ctx.ui_weak.upgrade() {
                w.set_anim_paused(paused);
            }
        });
    }
    // 4.7d — бегунок скорости: десятые множителя 1..20 (×0.1..×2.0).
    // Аниматор читает на каждом кадре — применяется мгновенно.
    {
        let ctx = viewer_ctx.clone();
        ui.on_anim_set_speed(move |tenths| {
            let tenths = tenths.clamp(1, 20);
            log::info!("anim: скорость → ×{}.{}", tenths / 10, tenths % 10);
            ctx.playback.set_speed_tenths(tenths as u32);
            if let Some(w) = ctx.ui_weak.upgrade() {
                w.set_anim_speed(tenths);
            }
        });
    }

    // --- Этап 1 — колбэки слайдшоу ---

    // 0.7.0 — «▶ Слайдшоу» из верхней панели проекта/папок (замечание
    // заказчика): запуск по ТЕКУЩЕМУ списку без входа в viewer. Viewer
    // открывается на ПЕРВОМ фото списка, очередь строится с него (тот же
    // контракт «старт с текущего элемента», что и у viewer-кнопки).
    // Существующая viewer-кнопка сохранена — не ломаем запуск с текущего.
    {
        let ctx = viewer_ctx.clone();
        ui.on_gallery_slideshow(move || {
            let count = lock_or_recover(&ctx.photos).len() as i32;
            if count == 0 {
                log::warn!("slideshow: список пуст — нечего показывать");
                return;
            }
            log::info!("slideshow: запуск из панели проекта ({count} элементов)");
            if let Some(w) = ctx.ui_weak.upgrade() {
                w.set_viewer_index(0);
                w.set_show_viewer(true);
                w.set_viewer_zoom(1.0);
                w.set_viewer_offset_x(0.0);
                w.set_viewer_offset_y(0.0);
                // 0.7.0 — ♥ первого элемента: viewer открыт, подсветка
                // должна быть актуальна сразу (как при обычном открытии).
                let fav = {
                    let p = lock_or_recover(&ctx.photos);
                    p.first()
                        .map(|ph| ctx.favorites.is_favorite(&ph.path))
                        .unwrap_or(false)
                };
                w.set_viewer_favorite(fav);
                w.window().set_fullscreen(true);
                log::info!("viewer: fullscreen ON");
            }
            ctx.last_direction.store(1, Ordering::SeqCst);
            // Очередь с первого элемента (он уже на экране — перехода нет).
            let skip = ctx.slideshow_skip_set();
            let started = ctx.slideshow.borrow_mut().start(count, 0, &skip);
            if !started {
                log::warn!("slideshow: показывать нечего (очередь пуста) — не запускаю");
                ctx.slideshow_sync_ui();
                return;
            }
            ctx.slideshow_sync_ui();
            // Стартовый элемент: единый switch_to_photo — проигрыватели
            // стартуют заново, события Static/Hold/Finished гарантированы.
            ctx.switch_to_photo(0, 0, true);
            ctx.slideshow_after_switch(0);
            ctx.slideshow_sync_timer();
        });
    }

    // 0.7.0 — блокировка автоскрытия: Slint шлёт агрегированный hold
    // (курсор над панелью slideshow/анимации или pointer pressed/dragging).
    // true → стоп hide-таймера (меню не исчезает во время взаимодействия);
    // false → обычный таймер 2.5с от СЕЙЧАС (ушли с панели / отпустили
    // бегунок — ровно по ТЗ: «после ухода/окончания interaction запускается
    // обычный таймер»). mouse_moved при hold=true таймер не трогает.
    {
        let ui_weak = ui.as_weak();
        let timer = controls_timer.clone();
        let hold = controls_hold.clone();
        ui.on_controls_hold_changed(move |on| {
            hold.set(on);
            if on {
                // Взаимодействие началось: панель должна остаться видимой,
                // таймер скрытия гасим ДО истечения.
                timer.stop();
                if let Some(w) = ui_weak.upgrade() {
                    w.set_controls_visible(true);
                }
            } else {
                // Взаимодействие закончилось: взводим обычный таймер 2.5с.
                let ui_weak = ui_weak.clone();
                timer.start(
                    slint::TimerMode::SingleShot,
                    std::time::Duration::from_millis(CONTROLS_HIDE_MS),
                    move || {
                        if let Some(w) = ui_weak.upgrade() {
                            w.set_controls_visible(false);
                        }
                    },
                );
            }
        });
    }

    // «▶ Слайдшоу» (верхняя кнопка): запуск с ТЕКУЩЕГО элемента или стоп.
    {
        let ctx = viewer_ctx.clone();
        ui.on_slideshow_toggle(move || {
            let running = ctx.slideshow.borrow().is_running();
            if running {
                log::info!("slideshow: стоп (кнопка)");
                ctx.slideshow_stop_ui();
                return;
            }
            // Запуск: очередь строится от текущего элемента (он первый).
            let count = lock_or_recover(&ctx.photos).len() as i32;
            let cur = ctx
                .ui_weak
                .upgrade()
                .map(|w| w.get_viewer_index())
                .unwrap_or(0);
            let skip = ctx.slideshow_skip_set();
            let started = ctx.slideshow.borrow_mut().start(count, cur, &skip);
            if !started {
                log::warn!("slideshow: показывать нечего (очередь пуста) — не запускаю");
                ctx.slideshow_sync_ui();
                return;
            }
            log::info!(
                "slideshow: запуск с index={cur} ({} элементов в очереди)",
                count
            );
            ctx.slideshow_sync_ui();
            // Стартовый элемент: перезапускаем через единый switch_to_photo —
            // потоки проигрывателя стартуют ЗАНОВО (события Static/Hold/
            // Finished гарантированы в любом состоянии элемента, даже если
            // анимация доиграла и встала на автопаузу до запуска слайдшоу).
            // Статика перезагрузится мгновенно из кэша (без мигания).
            ctx.last_direction.store(1, Ordering::SeqCst);
            ctx.switch_to_photo(cur, 0, true);
            ctx.slideshow_after_switch(cur);
            ctx.slideshow_sync_timer();
        });
    }
    // ⏸/▶ — пауза/продолжение слайдшоу.
    {
        let ctx = viewer_ctx.clone();
        ui.on_slideshow_pause(move || {
            let paused = !ctx.slideshow.borrow().is_paused();
            log::info!("slideshow: пауза → {paused}");
            ctx.slideshow.borrow_mut().set_paused(paused);
            ctx.slideshow_sync_ui();
            ctx.slideshow_sync_timer();
        });
    }
    // Интервал, сек: кламп 2..100 (контракт заказчика), применяется к
    // следующему тику (таймер перезапускается с новым интервалом).
    // 0.7.0 — сохраняется в settings.json (переживает перезапуск).
    {
        let ctx = viewer_ctx.clone();
        let settings = global_settings.clone();
        ui.on_slideshow_set_interval(move |secs| {
            let secs = clamp_interval(secs);
            log::info!("slideshow: интервал → {secs} сек");
            ctx.slideshow.borrow_mut().set_interval(secs);
            ctx.slideshow_sync_ui(); // свойство пишет sync (единая точка)
            ctx.slideshow_sync_timer();
            // 0.7.0 — персистентность: атомик + store на диск.
            settings
                .slideshow_interval
                .store(secs as u8, Ordering::Relaxed);
            crate::settings::store(&settings);
        });
    }
    // Порядок: sequential | random (random строится заново на проход).
    // 0.7.0 — сохраняется в settings.json (переживает перезапуск).
    {
        let ctx = viewer_ctx.clone();
        let settings = global_settings.clone();
        ui.on_slideshow_set_order(move |order| {
            let ord = SlideshowOrder::parse(&order);
            log::info!("slideshow: порядок → {}", ord.as_str());
            ctx.slideshow.borrow_mut().set_order(ord);
            // Очередь перестраивается от текущего элемента немедленно.
            let count = lock_or_recover(&ctx.photos).len() as i32;
            let cur = ctx
                .ui_weak
                .upgrade()
                .map(|w| w.get_viewer_index())
                .unwrap_or(0);
            let skip = ctx.slideshow_skip_set();
            let ok = ctx.slideshow.borrow_mut().rebuild_queue(cur, count, &skip);
            if !ok {
                ctx.slideshow_stop_ui();
            }
            ctx.slideshow_sync_ui(); // свойство пишет sync (единая точка)
            ctx.slideshow_sync_timer();
            // 0.7.0 — персистентность: атомик + store на диск.
            settings
                .slideshow_random
                .store(ord == SlideshowOrder::Random, Ordering::Relaxed);
            crate::settings::store(&settings);
        });
    }
    // Повтор очереди: после последнего элемента — новый проход.
    // 0.7.0 — сохраняется в settings.json (переживает перезапуск).
    {
        let ctx = viewer_ctx.clone();
        let settings = global_settings.clone();
        ui.on_slideshow_set_repeat(move |on| {
            log::info!("slideshow: повтор → {on}");
            ctx.slideshow.borrow_mut().set_repeat(on);
            ctx.slideshow_sync_ui(); // свойство пишет sync (единая точка)
                                     // 0.7.0 — персистентность: атомик + store на диск.
            settings.slideshow_repeat.store(on, Ordering::Relaxed);
            crate::settings::store(&settings);
        });
    }
    // Источник «только избранные»: очередь фильтруется по персистентному
    // хранилищу (этап 2 — JsonFavoritesStore).
    // 0.7.1 — фикс бага 0.7.0: при ПУСТОМ избранном rebuild_queue вернул
    // false → slideshow_stop_ui → slideshow-active=false, а панель
    // управления видна ТОЛЬКО при slideshow-active — она пропадала
    // навсегда. Теперь режим НЕ включается: откат флага (контроллер +
    // UI-свойство через sync), тост, слайдшоу продолжает обычную очередь.
    {
        let ctx = viewer_ctx.clone();
        ui.on_slideshow_set_favorites_only(move |on| {
            log::info!("slideshow: только избранные → {on}");
            // 0.7.1 — проверка ДО rebuild_queue: есть ли в текущем списке
            // хоть один путь, отмеченный ♥? Нет — режим не включаем вовсе.
            if on {
                let has_any = {
                    let p = lock_or_recover(&ctx.photos);
                    any_favorite(p.iter().map(|ph| &ph.path), |path| {
                        ctx.favorites.is_favorite(path)
                    })
                };
                if !has_any {
                    log::warn!("slideshow: избранных нет — режим не включаю, показываю тост");
                    // Откат favorites_only в false: в контроллере здесь, в
                    // UI-свойстве — единый sync ниже. Слайдшоу НЕ трогаем:
                    // обычная очередь продолжает идти, панель жива.
                    ctx.slideshow.borrow_mut().set_favorites_only(false);
                    ctx.slideshow_show_toast("Нет избранных — отметьте фото сердечком ♥");
                    ctx.slideshow_sync_ui();
                    return;
                }
            }
            ctx.slideshow.borrow_mut().set_favorites_only(on);
            let count = lock_or_recover(&ctx.photos).len() as i32;
            let cur = ctx
                .ui_weak
                .upgrade()
                .map(|w| w.get_viewer_index())
                .unwrap_or(0);
            let skip = ctx.slideshow_skip_set();
            let ok = ctx.slideshow.borrow_mut().rebuild_queue(cur, count, &skip);
            if !ok {
                log::warn!("slideshow: избранных нет — слайдшоу остановлено");
                ctx.slideshow_stop_ui();
            }
            ctx.slideshow_sync_ui(); // свойство пишет sync (единая точка)
            ctx.slideshow_sync_timer();
        });
    }
    // ♥ — добавить/убрать ТЕКУЩИЙ элемент из избранного (этап 2:
    // персистентный FavoritesStore — сохраняется на диск сразу, переживает
    // перезапуск приложения).
    {
        let ctx = viewer_ctx.clone();
        ui.on_slideshow_toggle_favorite(move || {
            let Some(w) = ctx.ui_weak.upgrade() else {
                return;
            };
            let idx = w.get_viewer_index();
            let path = {
                let p = lock_or_recover(&ctx.photos);
                match p.get(idx.max(0) as usize) {
                    Some(ph) => ph.path.clone(),
                    None => return,
                }
            };
            let now_fav = ctx.favorites.toggle(&path);
            log::info!(
                "slideshow: избранное {} → {}",
                if now_fav {
                    "добавлено"
                } else {
                    "снято"
                },
                path.display()
            );
            w.set_viewer_favorite(now_fav);
            // Источник «только ♥»: очередь могла измениться — пересобрать.
            if ctx.slideshow.borrow().favorites_only() {
                let count = lock_or_recover(&ctx.photos).len() as i32;
                let skip = ctx.slideshow_skip_set();
                let ok = ctx.slideshow.borrow_mut().rebuild_queue(idx, count, &skip);
                if !ok {
                    // 0.7.1 — сняли последний ♥: очередь опустела. Полный
                    // стоп прятал панель навсегда (тот же тупик, что у
                    // кнопки «только ♥» на пустом избранном — баг 0.7.0).
                    // Вместо стопа выходим из режима с тем же тостом:
                    // слайдшоу продолжается по обычной очереди.
                    log::warn!("slideshow: последний ♥ снят — выхожу из режима «только ♥»");
                    ctx.slideshow.borrow_mut().set_favorites_only(false);
                    let skip = ctx.slideshow_skip_set();
                    let ok = ctx.slideshow.borrow_mut().rebuild_queue(idx, count, &skip);
                    if ok {
                        ctx.slideshow_show_toast("Нет избранных — отметьте фото сердечком ♥");
                    } else {
                        // Показывать нечего вовсе (список пуст/целиком
                        // битый) — честный стоп.
                        ctx.slideshow_stop_ui();
                    }
                    ctx.slideshow_sync_ui(); // флаг режима сменился — пишем свойство
                }
                ctx.slideshow_sync_timer();
            }
        });
    }
    // Событие проигрывателя анимации (GIF-аниматор/видео-поток шлёт
    // (index, код)): Static → таймер, Hold (loop) → блокировка автоперехода,
    // Finished (конец без loop) → переход к следующему элементу очереди.
    {
        let ctx = viewer_ctx.clone();
        ui.on_slideshow_anim_event(move |index, code| {
            let event = AnimEvent::from_code(code);
            // Сверка индекса: событие актуально только для текущего кадра
            // (листание рвёт аниматор по поколению, но подстраховка).
            let cur = ctx
                .ui_weak
                .upgrade()
                .map(|w| w.get_viewer_index())
                .unwrap_or(-1);
            if index != cur {
                log::debug!("slideshow: событие анимации устарело ({index} ≠ {cur}) — игнор");
                return;
            }
            log::debug!("slideshow: событие анимации idx={index} → {event:?}");
            let count = lock_or_recover(&ctx.photos).len() as i32;
            let skip = ctx.slideshow_skip_set();
            let step = ctx
                .slideshow
                .borrow_mut()
                .on_anim_event(event, count, &skip);
            ctx.slideshow_apply_step(step);
        });
    }
    // 4.6c-fix4 — открыть папку с логами в Проводнике (Windows).
    // Папку берём из пути лога (logging::log_path), не дублируем знание.
    {
        ui.on_open_logs_folder(move || {
            let dir = crate::logging::log_path()
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            log::info!("debug: открыть папку логов: {}", dir.display());
            match std::process::Command::new("explorer").arg(&dir).spawn() {
                Ok(_) => {}
                Err(e) => log::error!("debug: не открыть папку логов: {e}"),
            }
        });
    }
    // 4.6c-fix4 — открыть сам лог в программе по умолчанию (блокнот).
    // «cmd /c start "" путь» — пустой заголовок обязателен: без него
    // start трактует путь в кавычках как заголовок окна.
    {
        ui.on_open_log_file(move || {
            let path = crate::logging::log_path();
            log::info!("debug: открыть лог: {}", path.display());
            match std::process::Command::new("cmd")
                .args(["/c", "start", "", &path.display().to_string()])
                .spawn()
            {
                Ok(_) => {}
                Err(e) => log::error!("debug: не открыть лог: {e}"),
            }
        });
    }
    // 4.6c-fix4 — сохранить копию лога: нативный диалог «куда» (rfd,
    // как у выбора папки проектов) в ОТДЕЛЬНОМ потоке (диалог блокирующий,
    // UI не вешаем), затем копируем файл. Ошибки логируем, не паникуем.
    {
        ui.on_save_log_copy(move || {
            std::thread::spawn(move || {
                let src = crate::logging::log_path();
                let dst = rfd::FileDialog::new()
                    .set_title("Куда сохранить копию лога")
                    .set_file_name("photo_explorer.log")
                    .save_file();
                let Some(dst) = dst else {
                    return; // отменили диалог — ничего не делаем
                };
                match std::fs::copy(&src, &dst) {
                    Ok(bytes) => {
                        log::info!(
                            "debug: копия лога сохранена ({} байт) → {}",
                            bytes,
                            dst.display()
                        )
                    }
                    Err(e) => log::error!("debug: не сохранить копию лога: {e}"),
                }
            });
        });
    }

    // --- Viewer колбэги ---
    // Открыть фото по индексу.
    // ВАЖНО: именно здесь включаем ПОЛНОЭКРАННЫЙ режим (как в играх) —
    // окно разворачивается на текущий монитор. Само приложение в обычном
    // оконном режиме; на весь экран уходит только просмотр фото.
    {
        let ctx = viewer_ctx.clone();
        let favorites = favorites_store.clone();
        ui.on_open_viewer(move |model_index| {
            // Этап 2 — экран «Избранное»: клик по карточке открывает
            // просмотрщик на ПОЛНОМ списке избранного (порядок добавления,
            // только доступные пути) с выбранного фото.
            if ctx
                .ui_weak
                .upgrade()
                .map(|w| w.get_favorites_mode())
                .unwrap_or(false)
            {
                use slint::Model;
                let path_str: Option<String> = {
                    let Some(w) = ctx.ui_weak.upgrade() else {
                        return;
                    };
                    let favs = w.get_favorites_list();
                    favs.row_data(model_index as usize)
                        .map(|it| it.source_path.to_string())
                };
                if !open_favorites_viewer(&ctx, &favorites, path_str) {
                    log::warn!("favorites: клик — нечего показать (путь недоступен?)");
                }
                return;
            }
            // 4.7a-fix — КОРЕНЬ рассинхрона «клик по миниатюре открывает
            // другое фото»: index из клика — это позиция в МОДЕЛИ
            // thumbnails, а photos — ДРУГОЙ список (расходятся при
            // батчах/досскане, урок 4.4c-6). Решение то же, что в
            // show_thumbnail: истина — ПУТЬ. Берём source_path из модели
            // и ищем индекс В PHOTOS по пути. Миниатюра-сирота (пути нет
            // в photos) — не открываем ничего.
            use slint::Model;
            let path_str: String = {
                let Some(w) = ctx.ui_weak.upgrade() else {
                    return;
                };
                let thumbs = w.get_thumbnails();
                let Some(item) = thumbs.row_data(model_index as usize) else {
                    log::warn!("viewer: клик по миниатюре {model_index} — нет в модели");
                    return;
                };
                item.source_path.to_string()
            };
            let index: i32 = {
                let p = lock_or_recover(&ctx.photos);
                match p
                    .iter()
                    .position(|ph| ph.path.to_string_lossy() == path_str)
                {
                    Some(i) => i as i32,
                    None => {
                        log::warn!(
                            "viewer: миниатюра «{path_str}» не найдена в photos — не открываем"
                        );
                        return;
                    }
                }
            };
            if index != model_index {
                log::debug!(
                    "[FIX] клик: модель={model_index}, photos={index} — рассинхрон, открыли по пути"
                );
            }
            log::info!("viewer: открыть фото index={index}");
            ctx.last_direction.store(1, Ordering::SeqCst); // 4.3e — открытие = «вперёд».
                                                           // 4.4c-2 — открытие кликом в random: синхронизируем shuffle_pos с
                                                           // открытым фото (иначе next/prev считали бы от старой позиции).
            if *ctx.nav_mode.borrow() == NavMode::Random {
                let order = ctx.shuffle_order.borrow();
                if let Some(order) = order.as_ref() {
                    if let Some(p) = order.iter().position(|&i| i == index) {
                        ctx.shuffle_pos.set(p as i32);
                    }
                }
            }
            if let Some(w) = ctx.ui_weak.upgrade() {
                w.set_viewer_index(index);
                w.set_show_viewer(true);
                // Сброс зума при открытии нового фото (иначе откроется зумленным).
                w.set_viewer_zoom(1.0);
                w.set_viewer_offset_x(0.0);
                w.set_viewer_offset_y(0.0);
                // Этап 2 — подсветка ♥: открытие фото сверяется с постоянным
                // хранилищем (раньше ♥ было пустым после запуска приложения).
                let fav = {
                    let p = lock_or_recover(&ctx.photos);
                    p.get(index.max(0) as usize)
                        .map(|ph| ctx.favorites.is_favorite(&ph.path))
                        .unwrap_or(false)
                };
                w.set_viewer_favorite(fav);
                // Полноэкранный режим на активном мониторе (где сейчас окно).
                w.window().set_fullscreen(true);
                log::info!("viewer: fullscreen ON");
            }
            // 4.3i — единый переход: одно поколение делят миниатюра (мгновенно
            // в единый viewer-image) и чёткое фото (перезапишет тот же слой).
            ctx.switch_to_photo(index, 0, true);
        });
    }
    // Закрыть viewer: выходим из полноэкранного режима, возвращаем оконный.
    // Этап 1 — слайдшоу останавливается вместе с просмотром (панель гаснет).
    {
        let ui_weak = ui.as_weak();
        let ctx = viewer_ctx.clone();
        ui.on_close_viewer(move || {
            log::info!("viewer: закрытие");
            if ctx.slideshow.borrow().is_running() {
                log::info!("slideshow: стоп (закрытие viewer)");
                ctx.slideshow_stop_ui();
            }
            if let Some(w) = ui_weak.upgrade() {
                w.set_show_viewer(false);
                w.window().set_fullscreen(false);
                log::info!("viewer: fullscreen OFF");
            }
        });
    }
    // Следующее/предыдущее фото — единая схема 4.4a: индекс считает ЧИСТАЯ
    // функция nav_next по режиму проекта (edge — стоп на краю / cycle —
    // заворот / random — случайный кадр; обе кнопки случайные — решение
    // заказчика). None = стоп на границе: остаёмся, ничего не грузим.
    // Без debounce (он затормаживал листание): грузим сразу.
    // 4.3i — слой один: миниатюра нового кадра сама перезаписывает viewer-image,
    // промежуточная очистка не нужна (она давала бы чёрный кадр-вспышку).
    {
        let ctx = viewer_ctx.clone();
        ui.on_viewer_next(move || {
            // Этап 1 — слайдшоу идёт: стрелка = ручной шаг очереди
            // (снимает loop-блокировку и продолжает показ).
            if ctx.slideshow.borrow().is_running() {
                let count = lock_or_recover(&ctx.photos).len() as i32;
                let skip = ctx.slideshow_skip_set();
                let step = ctx.slideshow.borrow_mut().manual_step(1, count, &skip);
                ctx.slideshow_apply_step(step);
                return;
            }
            ctx.last_direction.store(1, Ordering::SeqCst); // 4.3e — листаем вперёд.
            let count = lock_or_recover(&ctx.photos).len() as i32;
            let cur = ctx
                .ui_weak
                .upgrade()
                .map(|w| w.get_viewer_index())
                .unwrap_or(0);
            let mode = *ctx.nav_mode.borrow();
            // 4.4c — random идёт по перемешанному списку: next = следующая
            // ПОЗИЦИЯ в нём (порядок фиксирован — «назад» будет честным).
            let idx = match mode {
                NavMode::Random => {
                    let order = ctx.shuffle_order.borrow();
                    let Some(order) = order.as_ref() else {
                        return; // список не построен (сессия пуста) — выходим
                    };
                    let skip = ctx.skip_set(); // 4.7j — битые ∪ скрытые фильтром
                    let Some((np, photo)) = nav_random_next(order, ctx.shuffle_pos.get(), 1, &skip)
                    else {
                        return; // край перемешанного списка — стоп
                    };
                    drop(skip);
                    ctx.shuffle_pos.set(np);
                    photo
                }
                _ => {
                    let skip = ctx.skip_set(); // 4.7j — битые ∪ скрытые фильтром
                    let Some(idx) = nav_next(cur, count, 1, mode, &skip) else {
                        return; // edge: дошли до края — стоп, ничего не грузим
                    };
                    idx
                }
            };
            if let Some(w) = ctx.ui_weak.upgrade() {
                log::debug!("viewer: next → index={idx} (mode={})", mode.as_str());
                w.set_viewer_index(idx);
                w.set_viewer_zoom(1.0); // сброс зума для нового фото
                w.set_viewer_offset_x(0.0);
                w.set_viewer_offset_y(0.0);
                // 0.7.0 — ♥ нового элемента: кнопка в обычном просмотре
                // должна подсвечиваться при каждом переходе (как при
                // открытии и в слайдшоу).
                let fav = {
                    let p = lock_or_recover(&ctx.photos);
                    p.get(idx.max(0) as usize)
                        .map(|ph| ctx.favorites.is_favorite(&ph.path))
                        .unwrap_or(false)
                };
                w.set_viewer_favorite(fav);
            }
            // 4.3i — единый переход: одно поколение делят миниатюра и чёткое.
            ctx.switch_to_photo(idx, 0, true);
        });
    }
    // Предыдущее фото — та же схема (dir = −1); в random — предыдущая
    // позиция перемешанного списка (честный возврат просмотренного).
    {
        let ctx = viewer_ctx.clone();
        ui.on_viewer_prev(move || {
            // Этап 1 — слайдшоу идёт: стрелка = ручной шаг очереди.
            if ctx.slideshow.borrow().is_running() {
                let count = lock_or_recover(&ctx.photos).len() as i32;
                let skip = ctx.slideshow_skip_set();
                let step = ctx.slideshow.borrow_mut().manual_step(-1, count, &skip);
                ctx.slideshow_apply_step(step);
                return;
            }
            ctx.last_direction.store(-1, Ordering::SeqCst); // 4.3e — листаем назад.
            let count = lock_or_recover(&ctx.photos).len() as i32;
            let cur = ctx
                .ui_weak
                .upgrade()
                .map(|w| w.get_viewer_index())
                .unwrap_or(0);
            let mode = *ctx.nav_mode.borrow();
            let idx = match mode {
                NavMode::Random => {
                    let order = ctx.shuffle_order.borrow();
                    let Some(order) = order.as_ref() else {
                        return;
                    };
                    let skip = ctx.skip_set(); // 4.7j — битые ∪ скрытые фильтром
                    let Some((np, photo)) =
                        nav_random_next(order, ctx.shuffle_pos.get(), -1, &skip)
                    else {
                        return; // начало перемешанного списка — стоп
                    };
                    drop(skip);
                    ctx.shuffle_pos.set(np);
                    photo
                }
                _ => {
                    let skip = ctx.skip_set(); // 4.7j — битые ∪ скрытые фильтром
                    let Some(idx) = nav_next(cur, count, -1, mode, &skip) else {
                        return; // edge: дошли до первого фото — стоп (фикс «в минус»)
                    };
                    idx
                }
            };
            if let Some(w) = ctx.ui_weak.upgrade() {
                log::debug!("viewer: prev → index={idx} (mode={})", mode.as_str());
                w.set_viewer_index(idx);
                w.set_viewer_zoom(1.0); // сброс зума для нового фото
                w.set_viewer_offset_x(0.0);
                w.set_viewer_offset_y(0.0);
                // 0.7.0 — ♥ нового элемента: синхронизация при переходе
                // (см. viewer_next).
                let fav = {
                    let p = lock_or_recover(&ctx.photos);
                    p.get(idx.max(0) as usize)
                        .map(|ph| ctx.favorites.is_favorite(&ph.path))
                        .unwrap_or(false)
                };
                w.set_viewer_favorite(fav);
            }
            // 4.3i — единый переход: одно поколение делят миниатюра и чёткое.
            ctx.switch_to_photo(idx, 0, true);
        });
    }

    // 4.3e — авто-скип битого файла: воркер через request-skip просит показать
    // фото next-index в направлении dir. Защита от зацикливания: если
    // skip_depth превысил размер списка — все файлы битые, показываем плашку.
    // next-index и dir приходят из воркера; skip_depth — сколько уже скипнули.
    {
        let ctx = viewer_ctx.clone();
        // 4.4c-2 — в random dir ВАЖЕН: это направление шага по shuffle-списку
        // (воркер его не знает, но last_direction хранит последнее листание).
        // В edge/cycle dir по-прежнему не нужен (воркер прислал готовый
        // линейный next_index).
        // 4.3h — my_gen: поколение, при котором воркер нашёл битый файл.
        ui.on_request_skip(move |next_index, dir, skip_depth, my_gen| {
            // 4.3h — ГЛАВНЫЙ фикс: скип, как и обычная загрузка, сверяет
            // поколение. Если пользователь уже листнул дальше (generation ушёл
            // вперёд), устаревший скип игнорируется — он больше не накладывает
            // свой кадр поверх актуального («в фоне один, поверх другой»).
            if ctx.generation.load(Ordering::SeqCst) != my_gen as u64 {
                log::debug!(
                    "request-skip: устарел my={my_gen} cur={}",
                    ctx.generation.load(Ordering::SeqCst)
                );
                return;
            }
            let count = lock_or_recover(&ctx.photos).len() as i32;
            // Защита от зацикливания: перепробовали больше, чем файлов в списке.
            if skip_depth > count || count == 0 {
                log::error!(
                    "request-skip: все файлы битые (depth={skip_depth}, count={count}) — плашка"
                );
                if let Some(w) = ctx.ui_weak.upgrade() {
                    w.set_viewer_image(slint::Image::default());
                    w.set_viewer_error("Файл не открывается".into());
                }
                return;
            }
            // 4.4c-3 — помечаем битый индекс (пришёл от воркера как next_index
            // минус dir = сам битый): навигация всех режимов его пропустит.
            let broken_idx = next_index - dir;
            if broken_idx >= 0 && broken_idx < count {
                ctx.broken.borrow_mut().insert(broken_idx);
            }
            // 4.4c-2 — в random скип идёт ПО ПЕРЕМЕШАННОМУ СПИСКУ, а не к
            // линейному соседу: иначе случайный кадр «убегал» на линейного
            // соседа (в логе: random дал 1531 → битый → скип линейно прыгал
            // 1532→1533→1534, кадр «сам сменялся», shuffle_pos рассинхронился).
            // Берём следующую позицию порядка от текущей shuffle_pos в
            // направлении dir; shuffle_pos синхронно обновляем.
            let mode = *ctx.nav_mode.borrow();
            let idx = if mode == NavMode::Random {
                let order = ctx.shuffle_order.borrow();
                let Some(order) = order.as_ref() else {
                    // Список не построен (пустая сессия) — плашка.
                    if let Some(w) = ctx.ui_weak.upgrade() {
                        w.set_viewer_image(slint::Image::default());
                        w.set_viewer_error("Файл не открывается".into());
                    }
                    return;
                };
                let dir_list = if dir == 0 { 1 } else { dir };
                let skip = ctx.skip_set(); // 4.7j — битые ∪ скрытые фильтром
                match nav_random_next(order, ctx.shuffle_pos.get(), dir_list, &skip) {
                    Some((np, photo)) => {
                        ctx.shuffle_pos.set(np); // синхронизация с показанным
                        photo
                    }
                    None => {
                        // Край перемешанного списка — плашка (как edge).
                        log::error!(
                            "request-skip: край shuffle-списка (pos={}, dir={dir_list}) — плашка",
                            ctx.shuffle_pos.get()
                        );
                        if let Some(w) = ctx.ui_weak.upgrade() {
                            w.set_viewer_image(slint::Image::default());
                            w.set_viewer_error("Файл не открывается".into());
                        }
                        return;
                    }
                }
            } else {
                // 4.3g — фикс «скипа через один»: воркер уже прислал ЦЕЛЕВОЙ
                // next_index (= битый index + dir), повторно dir НЕ прибавляем.
                // 4.4c-3 — если ЦЕЛЕВОЙ тоже битый (уже в broken) — шагаем
                // дальше по направлению, пока не найдём годное (без загрузки).
                let skip = ctx.skip_set(); // 4.7j — битые ∪ скрытые фильтром
                let mut idx = next_index;
                loop {
                    if idx < 0 || idx >= count {
                        // Достигли края и дальше годных нет — плашка.
                        log::error!(
                            "request-skip: край списка (idx={idx}, count={count}) — плашка"
                        );
                        if let Some(w) = ctx.ui_weak.upgrade() {
                            w.set_viewer_image(slint::Image::default());
                            w.set_viewer_error("Файл не открывается".into());
                        }
                        return;
                    }
                    if !skip.contains(&idx) {
                        break; // годное — сюда
                    }
                    idx += dir; // битое — дальше по направлению
                }
                idx
            };
            log::debug!(
                "request-skip: скип → index={idx} (depth={skip_depth}, mode={})",
                mode.as_str()
            );
            if let Some(w) = ctx.ui_weak.upgrade() {
                w.set_viewer_index(idx);
                w.set_viewer_zoom(1.0);
                w.set_viewer_offset_x(0.0);
                w.set_viewer_offset_y(0.0);
            }
            // Этап 1 — скип увёл с элемента очереди слайдшоу: синхронизируем
            // очередь с фактически показанным (иначе следующий автопереход
            // вернул бы на уже просмотренный элемент).
            if ctx.slideshow.borrow().is_running() {
                let count = lock_or_recover(&ctx.photos).len() as i32;
                let skip_set = ctx.slideshow_skip_set();
                let ok = ctx.slideshow.borrow_mut().resync_to(idx, count, &skip_set);
                if !ok {
                    ctx.slideshow_stop_ui();
                }
                ctx.slideshow_after_switch(idx);
                ctx.slideshow_sync_timer();
            }
            // 4.3i — переход скипа устроен как у next/prev: единый
            // switch_to_photo (одно поколение делят миниатюра и чёткое).
            // skip_depth уходит в задачу воркера: если и этот файл битый,
            // воркер снова попросит скип.
            // 4.4c-3 — show_thumb=false: НЕ показываем миниатюру кандидата
            // скипа — он ещё не проверен (если битый, миниатюра не мелькнёт).
            ctx.switch_to_photo(idx, skip_depth as u32, false);
        });
    }

    // 4.3e — автоскрытие управления: по движению мыши показываем кнопки
    // и перезапускаем таймер на 2.5с; по истечении — гасим.
    // 0.7.0 — hold (курсор над панелью или pointer pressed/dragging)
    // БЛОКИРУЕТ автоскрытие: таймер не взводится, пока hold активен.
    // После ухода/отпускания hold=false — следующий mouse_moved (или
    // отпускание) взводит обычный таймер 2.5с. Фокус vs.focus() не тронут.
    {
        let ui_weak = ui.as_weak();
        let timer = controls_timer.clone();
        let hold = controls_hold.clone();
        ui.on_mouse_moved(move || {
            if let Some(w) = ui_weak.upgrade() {
                w.set_controls_visible(true);
                // 0.7.0 — идёт взаимодействие с панелью: таймер скрытия
                // не взводим (меню не должно исчезать под курсором).
                if hold.get() {
                    return;
                }
                let ui_weak = ui_weak.clone();
                timer.start(
                    slint::TimerMode::SingleShot,
                    std::time::Duration::from_millis(CONTROLS_HIDE_MS),
                    move || {
                        if let Some(w) = ui_weak.upgrade() {
                            w.set_controls_visible(false);
                        }
                    },
                );
            }
        });
    }

    // 4.3b — зум к курсору: пересчёт масштаба и смещения.
    // mx,my — позиция курсора относительно центра viewport (px). up — приблизить/отдалить.
    // Формула zoom-to-point: offset' = cursor - (cursor - offset) * (zoom'/zoom),
    // чтобы точка изображения под курсором осталась под курсором.
    // 4.3f — добавлен кламп offset «край в край»: фото нельзя утащить/зазумить
    // за пределы экрана (упирается краем в край viewport, как в классических
    // просмотрщиках). Для этого slint передаёт размеры viewport (vw, vh).
    {
        let ui_weak = ui.as_weak();
        const ZOOM_STEP: f32 = 1.2; // шаг масштаба на одно деление колеса
        const ZOOM_MIN: f32 = 1.0; // не меньше вписанного
        const ZOOM_MAX: f32 = 10.0; // предел приближения
        ui.on_viewer_zoom_at(move |mx, my, up, vw, vh, iw, ih| {
            if let Some(w) = ui_weak.upgrade() {
                let zoom = w.get_viewer_zoom();
                let new_zoom = if up {
                    (zoom * ZOOM_STEP).min(ZOOM_MAX)
                } else {
                    (zoom / ZOOM_STEP).max(ZOOM_MIN)
                };
                if (new_zoom - zoom).abs() < 1e-6 {
                    return; // упёрлись в предел — ничего не делаем
                }
                // offset' = cursor - (cursor - offset) * (new_zoom / zoom)
                let ox = w.get_viewer_offset_x();
                let oy = w.get_viewer_offset_y();
                let k = new_zoom / zoom;
                let new_ox = mx - (mx - ox) * k;
                let new_oy = my - (my - oy) * k;
                // 4.3g — кламп «край в край» ПО КАРТИНКЕ (contain-fit):
                // у узких/широких фото картинка меньше элемента vp*zoom.
                let new_ox = clamp_offset(new_ox, new_zoom, vw, iw, ih, vh);
                let new_oy = clamp_offset(new_oy, new_zoom, vh, ih, iw, vw);
                // При возврате к zoom=1 центрируем (offset=0), чтобы фото встало ровно.
                if (new_zoom - 1.0).abs() < 1e-6 {
                    w.set_viewer_offset_x(0.0);
                    w.set_viewer_offset_y(0.0);
                } else {
                    w.set_viewer_offset_x(new_ox);
                    w.set_viewer_offset_y(new_oy);
                }
                w.set_viewer_zoom(new_zoom);
                log::debug!(
                    "viewer: zoom {zoom:.2}→{new_zoom:.2}, offset ({new_ox:.0},{new_oy:.0})"
                );
            }
        });
    }
    // 4.3f — инкрементальный pan: добавить к offset дельту мыши (dx, dy) с клампом
    // «край в край» по размерам viewport (vw, vh). Вызывается из slint на каждом
    // pointer-move с зажатой ЛКМ (zoom>1). Инкрементальность убирает конфликт
    // с зумом: pan не опирается на замороженный стартовый offset.
    {
        let ui_weak = ui.as_weak();
        ui.on_viewer_pan_by(move |dx, dy, vw, vh, iw, ih| {
            if let Some(w) = ui_weak.upgrade() {
                let zoom = w.get_viewer_zoom();
                // 4.3g — кламп по КАРТИНКЕ (contain-fit), не по элементу.
                let new_ox = clamp_offset(w.get_viewer_offset_x() + dx, zoom, vw, iw, ih, vh);
                let new_oy = clamp_offset(w.get_viewer_offset_y() + dy, zoom, vh, ih, iw, vw);
                w.set_viewer_offset_x(new_ox);
                w.set_viewer_offset_y(new_oy);
            }
        });
    }

    ui.run()
}
