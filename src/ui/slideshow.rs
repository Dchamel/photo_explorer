//! Слайдшоу (этап 1 плана «Слайдшоу + избранное»): очередь показа,
//! порядок, повтор и блокировки автоперехода.
//!
//! Чистая логика без Slint (KISS/тестируемость): контроллер [`Slideshow`]
//! хранит очередь индексов и позицию, UI-слой (`mod.rs`) подписывает на
//! его решения таймер интервала и переходы `switch_to_photo`.
//!
//! Требования заказчика, реализованные здесь:
//! * старт с текущего элемента — он первый в очереди ([`Slideshow::start`]);
//! * интервал 2..100 сек (кламп [`clamp_interval`]);
//! * порядок sequential/random; random строится ЗАНОВО на каждый новый
//!   запуск/повторный проход, текущий элемент — первый ([`build_queue`]);
//! * повтор очереди ([`Slideshow::set_repeat`]): после последнего
//!   элемента очередь перестраивается от текущего;
//! * GIF/видео: без loop — переход после конца ([`AnimEvent::Finished`]),
//!   с loop — автопереход заблокирован до ручной стрелки
//!   ([`AnimEvent::Hold`] + [`Slideshow::manual_step`]);
//! * переходы без fade/slide-анимаций — UI просто вызывает switch_to_photo.
//!
//! Избранное: источник очереди «только избранные» — флаг
//! [`Slideshow::set_favorites_only`]; сами пути передаются снаружи как
//! skip-множество (UI решает, кто «не избран»; хранилище — этап 2).
//! 0.7.1: UI не включает режим при пустом избранном — проверка
//! [`any_favorite`] ДО перестройки очереди (баг 0.7.0: пустая очередь
//! останавливала слайдшоу, панель управления исчезала навсегда).
//!
//! Инвариант позиции: `pos` указывает на последний ПОКАЗАННЫЙ элемент
//! очереди; −1 = текущий экранный элемент вне очереди (например, не
//! избран при источнике «только ♥») — следующий шаг покажет `queue[0]`.

use std::collections::HashSet;
use std::time::Duration;

/// Минимальный интервал слайдшоу, сек (требование заказчика: 2..100).
pub const INTERVAL_MIN_SECS: i32 = 2;
/// Максимальный интервал слайдшоу, сек.
pub const INTERVAL_MAX_SECS: i32 = 100;
/// Интервал по умолчанию, сек.
pub const INTERVAL_DEFAULT_SECS: i32 = 5;

/// Кламп интервала слайдшоу в 2..100 сек. Чистая функция.
pub fn clamp_interval(secs: i32) -> i32 {
    secs.clamp(INTERVAL_MIN_SECS, INTERVAL_MAX_SECS)
}

/// Порядок показа слайдшоу.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlideshowOrder {
    /// Последовательный: циклически от текущего элемента.
    Sequential,
    /// Случайный: свежая перестановка на каждый проход.
    Random,
}

impl SlideshowOrder {
    /// Строка для UI-свойства и логов ("sequential" | "random").
    pub fn as_str(&self) -> &'static str {
        match self {
            SlideshowOrder::Sequential => "sequential",
            SlideshowOrder::Random => "random",
        }
    }

    /// Разбор строки UI; неизвестное значение → Sequential (предсказуемо).
    pub fn parse(s: &str) -> Self {
        match s {
            "random" => SlideshowOrder::Random,
            _ => SlideshowOrder::Sequential,
        }
    }
}

/// Расширения потенциально анимированных элементов (картинки с кадрами +
/// видео): для них слайдшоу ждёт события проигрывателя вместо таймера.
/// Чистая функция (сравнение без учёта регистра).
pub fn is_animated_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "gif" | "png" | "apng" | "webp" | "mp4" | "webm" | "mov" | "mkv" | "avi"
    )
}

/// 0.7.1 — есть ли среди путей хоть один избранный? Проверка ДО
/// [`Slideshow::rebuild_queue`] в обработчике «только ♥»: включать режим
/// при пустом избранном нельзя — пустая очередь возвращала false из
/// rebuild, слайдшоу останавливалось и панель управления исчезала
/// навсегда (баг 0.7.0). Чистая функция: UI-обработчик делегирует
/// решение ей, чтобы логику можно было тестировать без Slint.
pub fn any_favorite<I, F>(paths: I, is_favorite: F) -> bool
where
    I: IntoIterator,
    I::Item: AsRef<std::path::Path>,
    F: Fn(&std::path::Path) -> bool,
{
    paths.into_iter().any(|p| is_favorite(p.as_ref()))
}

/// Событие от проигрывателя анимации (GIF/видео) для слайдшоу.
/// Через Slint передаётся кодом: [`AnimEvent::code`] / [`AnimEvent::from_code`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimEvent {
    /// Элемент статичный (кадров ≤ 1, видео не открылось) — показ по таймеру.
    Static,
    /// Анимация зациклена (loop): автопереход заблокирован до ручной стрелки.
    Hold,
    /// Анимация доиграла до конца (без loop): перейти к следующему элементу.
    Finished,
}

impl AnimEvent {
    /// Код события для Slint-колбэка (i32).
    pub fn code(self) -> i32 {
        match self {
            AnimEvent::Static => 0,
            AnimEvent::Hold => 1,
            AnimEvent::Finished => 2,
        }
    }

    /// Обратное преобразование кода (мусор → Static).
    pub fn from_code(code: i32) -> Self {
        match code {
            1 => AnimEvent::Hold,
            2 => AnimEvent::Finished,
            _ => AnimEvent::Static,
        }
    }
}

/// Решение контроллера для UI-слоя.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Перейти к элементу с этим индексом.
    Show(i32),
    /// Очередь исчерпана (repeat выключен) — слайдшоу останавливается
    /// (контроллер уже сбросил running; UI гасит панель и таймер).
    Finished,
}

/// Строит очередь показа: ТЕКУЩИЙ элемент первый, далее — по порядку
/// (sequential: циклически от текущего) или перемешанные (random —
/// свежая перестановка на каждый вызов = каждый новый проход).
/// `skip` — индексы, исключённые из показа (битые ∪ скрытые фильтром ∪
/// не-избранные при источнике «только избранные»). Если текущий элемент
/// сам в skip, очередь начинается с первого допустимого (текущий останется
/// «виртуально перед очередью» — см. инвариант pos в [`Slideshow`]).
/// Чистая функция.
pub fn build_queue(count: i32, start: i32, order: SlideshowOrder, skip: &HashSet<i32>) -> Vec<i32> {
    // Допустимые индексы по возрастанию.
    let valid: Vec<i32> = (0..count.max(0)).filter(|i| !skip.contains(i)).collect();
    if valid.is_empty() {
        return Vec::new();
    }
    // Текущий элемент: если он допустим — он первый; иначе начинаем с
    // первого допустимого (на практике текущий почти всегда допустим).
    let pos = valid.iter().position(|&i| i == start).unwrap_or(0);
    match order {
        SlideshowOrder::Sequential => {
            // Циклически от текущего: [start, start+1, …, N-1, 0, …, start-1].
            let mut queue = valid[pos..].to_vec();
            queue.extend_from_slice(&valid[..pos]);
            queue
        }
        SlideshowOrder::Random => {
            // Текущий первый, ОСТАЛЬНЫЕ — перемешанные: порядок строится
            // заново на каждый вызов (требование заказчика).
            use rand::seq::SliceRandom;
            let mut rest: Vec<i32> = valid[..pos]
                .iter()
                .chain(valid[pos + 1..].iter())
                .copied()
                .collect();
            rest.shuffle(&mut rand::thread_rng());
            let mut queue = Vec::with_capacity(valid.len());
            queue.push(valid[pos]);
            queue.extend(rest);
            queue
        }
    }
}

/// Контроллер слайдшоу: чистое состояние без Slint — легко тестировать.
///
/// UI-слой планирует таймер интервала только когда автопереход разрешён:
/// `running && !paused && !hold && !anim_wait` (см. `slideshow_sync_timer`
/// в mod.rs); события анимации и ручные стрелки переключают эти флаги.
#[derive(Debug)]
pub struct Slideshow {
    order: SlideshowOrder,
    interval: Duration,
    repeat: bool,
    favorites_only: bool,
    running: bool,
    paused: bool,
    /// Loop-анимация держит элемент: автопереход заблокирован до ручной стрелки.
    hold: bool,
    /// Ждём событие проигрывателя (Static/Hold/Finished) вместо таймера.
    anim_wait: bool,
    queue: Vec<i32>,
    /// Позиция последнего показанного элемента очереди; −1 — текущий
    /// экранный элемент вне очереди (следующий шаг покажет queue[0]).
    pos: i32,
}

impl Slideshow {
    /// Контроллер с настройками по умолчанию: sequential, 5 сек, без повтора.
    pub fn new() -> Self {
        Self {
            order: SlideshowOrder::Sequential,
            interval: Duration::from_secs(clamp_interval(INTERVAL_DEFAULT_SECS) as u64),
            repeat: false,
            favorites_only: false,
            running: false,
            paused: false,
            hold: false,
            anim_wait: false,
            queue: Vec::new(),
            pos: 0,
        }
    }

    /// Слайдшоу идёт?
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Пауза?
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Автопереход заблокирован loop-анимацией?
    pub fn is_hold(&self) -> bool {
        self.hold
    }

    /// Ждём событие анимации (таймер не тикает)?
    pub fn is_anim_wait(&self) -> bool {
        self.anim_wait
    }

    /// Текущий интервал.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Текущий порядок.
    pub fn order(&self) -> SlideshowOrder {
        self.order
    }

    /// Повтор очереди включён?
    pub fn repeat(&self) -> bool {
        self.repeat
    }

    /// Источник «только избранные»?
    pub fn favorites_only(&self) -> bool {
        self.favorites_only
    }

    /// Запуск с текущего элемента: он становится первым в очереди
    /// (перехода НЕ происходит — элемент уже на экране). Если текущий
    /// исключён фильтром (skip), очередь начинается с первого допустимого.
    /// Возвращает false, если показывать нечего (пустая очередь).
    pub fn start(&mut self, count: i32, current: i32, skip: &HashSet<i32>) -> bool {
        self.queue = build_queue(count, current, self.order, skip);
        if self.queue.is_empty() {
            self.running = false;
            return false;
        }
        self.pos = if self.queue[0] == current { 0 } else { -1 };
        self.running = true;
        self.paused = false;
        self.hold = false;
        self.anim_wait = false;
        true
    }

    /// Остановить слайдшоу (очередь сбрасывается; настройки живут).
    pub fn stop(&mut self) {
        self.running = false;
        self.paused = false;
        self.hold = false;
        self.anim_wait = false;
        self.queue.clear();
        self.pos = 0;
    }

    /// Пауза/продолжение (таймер и автопереходы замирают/возобновляются).
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    /// Автопереход (тик таймера ИЛИ конец анимации). None = не переходить
    /// (не идёт/пауза/hold/anim_wait). `Step::Finished` = очередь кончилась —
    /// контроллер останавливается, UI гасит панель и таймер.
    pub fn auto_advance(&mut self, count: i32, skip: &HashSet<i32>) -> Option<Step> {
        if !self.running || self.paused || self.hold || self.anim_wait {
            return None;
        }
        self.step_forward(count, skip)
    }

    /// Ручная стрелка (dir = +1 next / −1 prev): снимает блокировки
    /// (hold/anim_wait — требование: «ручная стрелка снимает блокировку
    /// и продолжает очередь») и шагает по очереди.
    pub fn manual_step(&mut self, dir: i32, count: i32, skip: &HashSet<i32>) -> Option<Step> {
        if !self.running {
            return None;
        }
        self.hold = false;
        self.anim_wait = false;
        if self.queue.is_empty() {
            return None;
        }
        if dir >= 0 {
            return self.step_forward(count, skip);
        }
        // Назад: честный возврат по очереди; на первом элементе без
        // повтора — стоп, с повтором — в конец текущей очереди.
        let len = self.queue.len() as i32;
        if self.pos > 0 {
            self.pos -= 1;
            Some(Step::Show(self.queue[self.pos as usize]))
        } else if self.repeat {
            self.pos = len - 1;
            Some(Step::Show(self.queue[self.pos as usize]))
        } else {
            None
        }
    }

    /// Событие от анимации ТЕКУЩЕГО элемента (UI уже сверил индексы).
    /// Static → отпустить таймер; Hold → блокировка; Finished → переход
    /// (на паузе слайдшоу — только отпустить таймер: по resume UI
    /// запланирует интервал, последний кадр «досматривается»).
    pub fn on_anim_event(
        &mut self,
        event: AnimEvent,
        count: i32,
        skip: &HashSet<i32>,
    ) -> Option<Step> {
        if !self.running {
            return None;
        }
        match event {
            AnimEvent::Static => {
                // Статика не может «держать» (loop) — снимаем обе блокировки.
                self.anim_wait = false;
                self.hold = false;
                None // UI запланирует таймер (sync)
            }
            AnimEvent::Hold => {
                self.hold = true;
                self.anim_wait = false;
                None
            }
            AnimEvent::Finished => {
                self.hold = false;
                self.anim_wait = false;
                if self.paused {
                    None
                } else {
                    self.step_forward(count, skip)
                }
            }
        }
    }

    /// Интервал (кламп 2..100 сек); применяется к СЛЕДУЮЩЕМУ тику таймера.
    pub fn set_interval(&mut self, secs: i32) {
        self.interval = Duration::from_secs(clamp_interval(secs) as u64);
    }

    /// Смена порядка (только флаг): очередь перестраивает вызывающий через
    /// [`Slideshow::rebuild_queue`] — он знает текущий экранный индекс.
    pub fn set_order(&mut self, order: SlideshowOrder) {
        self.order = order;
    }

    /// Повтор очереди: после последнего элемента — новый проход
    /// (random каждый проход строится заново, текущий — первый).
    pub fn set_repeat(&mut self, repeat: bool) {
        self.repeat = repeat;
    }

    /// Источник «только избранные» (только флаг): очередь перестраивает
    /// вызывающий через [`Slideshow::rebuild_queue`] — skip-множество
    /// зависит от этого флага, поэтому считается ПОСЛЕ его установки.
    pub fn set_favorites_only(&mut self, only: bool) {
        self.favorites_only = only;
    }

    /// Перестроить очередь от указанного (текущего экранного) элемента —
    /// смена порядка/источника «на лету». Текущий становится первым; если
    /// он исключён фильтром — встаёт «виртуально перед очередью» (pos = −1).
    /// Возвращает false, если очередь стала пустой (показывать нечего —
    /// вызывающему стоит остановить слайдшоу).
    pub fn rebuild_queue(&mut self, current: i32, count: i32, skip: &HashSet<i32>) -> bool {
        if !self.running {
            return true; // не идёт — перестраивать нечего (не ошибка)
        }
        self.queue = build_queue(count, current, self.order, skip);
        self.pos = if self.queue.first() == Some(&current) {
            0
        } else {
            -1
        };
        !self.queue.is_empty()
    }

    /// Синхронизация очереди с фактически показанным индексом (авто-скип
    /// битого уводит с элемента очереди): индекс в очереди — встаём на его
    /// позицию; вне очереди — очередь перестраивается от него. Возвращает
    /// false, если очередь стала пустой.
    pub fn resync_to(&mut self, index: i32, count: i32, skip: &HashSet<i32>) -> bool {
        if !self.running {
            return true; // не идёт — синхронизировать нечего
        }
        if let Some(p) = self.queue.iter().position(|&i| i == index) {
            self.pos = p as i32;
            return true;
        }
        self.queue = build_queue(count, index, self.order, skip);
        self.pos = if self.queue.first() == Some(&index) {
            0
        } else {
            -1
        };
        !self.queue.is_empty()
    }

    /// Ручная установка блокировки loop (старт слайдшоу на уже играющей
    /// зацикленной анимации — автопереход блокируем сразу).
    pub fn set_hold(&mut self, hold: bool) {
        self.hold = hold;
    }

    /// Ручная установка ожидания анимации (переход на GIF/видео: таймер
    /// молчит, пока проигрыватель не сообщит Static/Hold/Finished).
    pub fn set_anim_wait(&mut self, wait: bool) {
        self.anim_wait = wait;
    }

    /// Шаг вперёд по очереди; на конце — стоп (без повтора) или новый
    /// проход (повтор: очередь строится ЗАНОВО от текущего — random
    /// перемешивается, требование заказчика).
    fn step_forward(&mut self, count: i32, skip: &HashSet<i32>) -> Option<Step> {
        let len = self.queue.len() as i32;
        if len == 0 {
            self.running = false;
            return Some(Step::Finished);
        }
        if self.pos + 1 < len {
            self.pos += 1;
            return Some(Step::Show(self.queue[self.pos as usize]));
        }
        if !self.repeat {
            self.running = false;
            return Some(Step::Finished);
        }
        // Новый проход: очередь заново от текущего элемента.
        let current = self.queue[self.pos.max(0) as usize];
        self.queue = build_queue(count, current, self.order, skip);
        if self.queue.is_empty() {
            self.running = false;
            return Some(Step::Finished);
        }
        self.pos = 0; // queue[0] = текущий (уже на экране)
        if self.queue.len() > 1 {
            self.pos = 1; // следующим показываем второй элемент очереди
            Some(Step::Show(self.queue[self.pos as usize]))
        } else {
            Some(Step::Show(self.queue[0])) // единственный элемент — показ снова
        }
    }
}

impl Default for Slideshow {
    fn default() -> Self {
        Self::new()
    }
}

/// Временная заглушка хранилища избранного (этап 1): in-memory множество
/// путей, живёт до закрытия приложения. Реализует контракт
/// [`crate::core::ports::FavoritesStore`]. Этап 2 подменил её в UI
/// персистентным хранилищем [`crate::favorites::JsonFavoritesStore`]
/// (JSON рядом с сессиями), не меняя порт; сама заглушка ОСТАВЛЕНА для
/// тестов контракта порта (см. тест ниже) — в рантайме не используется.
/// `RefCell` — внутренняя изменяемость без `unsafe`: заглушка живёт в
/// UI-потоке (единственный писатель), borrow-паники исключены контрактом
/// (никакой reentrancy при toggle нет).
#[allow(dead_code)] // этап 2: используется только в cfg(test)
#[derive(Debug, Default)]
pub struct MemoryFavorites {
    paths: std::cell::RefCell<HashSet<std::path::PathBuf>>,
}

#[allow(dead_code)] // этап 2: используется только в cfg(test)
impl MemoryFavorites {
    pub fn new() -> Self {
        Self::default()
    }
}

impl crate::core::ports::FavoritesStore for MemoryFavorites {
    fn is_favorite(&self, path: &std::path::Path) -> bool {
        self.paths.borrow().contains(path)
    }

    fn toggle(&self, path: &std::path::Path) -> bool {
        let mut set = self.paths.borrow_mut();
        if set.remove(path) {
            false
        } else {
            set.insert(path.to_path_buf());
            true
        }
    }

    fn favorites(&self) -> Vec<std::path::PathBuf> {
        self.paths.borrow().iter().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Этап 2 — контракт порта FavoritesStore через in-memory заглушку:
    /// заглушка осталась в коде именно для тестов (персистентный адаптер
    /// тестируется отдельно в src/favorites/mod.rs + tests/favorites_tests.rs).
    #[test]
    fn memory_favorites_fulfills_store_contract() {
        use crate::core::ports::FavoritesStore as _;
        let fav = MemoryFavorites::new();
        let p = std::path::Path::new("C:/photos/cat.jpg");
        assert!(!fav.is_favorite(p));
        assert!(fav.toggle(p), "первый toggle — добавил");
        assert!(fav.is_favorite(p));
        assert!(!fav.toggle(p), "второй toggle — снял");
        assert!(fav.favorites().is_empty());
    }

    fn no_skip() -> HashSet<i32> {
        HashSet::new()
    }

    #[test]
    fn interval_clamped_to_requirements() {
        assert_eq!(clamp_interval(1), 2); // ниже минимума → 2
        assert_eq!(clamp_interval(2), 2);
        assert_eq!(clamp_interval(50), 50); // внутри диапазона — как есть
        assert_eq!(clamp_interval(100), 100);
        assert_eq!(clamp_interval(101), 100); // выше максимума → 100
    }

    #[test]
    fn animated_ext_table() {
        // Анимации и видео — ждём проигрывателя.
        for ext in [
            "gif", "PNG", "webp", "apng", "mp4", "WEBM", "mov", "mkv", "avi",
        ] {
            assert!(is_animated_ext(ext), "{ext} должен быть анимированным");
        }
        // Статика — таймер.
        for ext in ["jpg", "jpeg", "bmp", "txt", ""] {
            assert!(!is_animated_ext(ext), "{ext} не анимированный");
        }
    }

    #[test]
    fn sequential_queue_starts_from_current() {
        // 5 фото, текущий 3 → циклически: [3, 4, 0, 1, 2].
        let q = build_queue(5, 3, SlideshowOrder::Sequential, &no_skip());
        assert_eq!(q, vec![3, 4, 0, 1, 2]);
    }

    #[test]
    fn sequential_queue_excludes_skip() {
        // 4 скрыт фильтром → [3, 0, 1, 2].
        let skip: HashSet<i32> = [4].into_iter().collect();
        let q = build_queue(5, 3, SlideshowOrder::Sequential, &skip);
        assert_eq!(q, vec![3, 0, 1, 2]);
    }

    #[test]
    fn random_queue_current_first_and_bijection() {
        // Текущий первый; остальные — биекция допустимых.
        let q = build_queue(10, 7, SlideshowOrder::Random, &no_skip());
        assert_eq!(q[0], 7, "текущий элемент — первый");
        assert_eq!(q.len(), 10);
        let mut sorted = q.clone();
        sorted.sort();
        assert_eq!(
            sorted,
            (0..10).collect::<Vec<i32>>(),
            "каждый ровно один раз"
        );
    }

    #[test]
    fn random_queue_excludes_skip() {
        let skip: HashSet<i32> = [2, 7].into_iter().collect();
        let q = build_queue(10, 5, SlideshowOrder::Random, &skip);
        assert_eq!(q[0], 5);
        assert_eq!(q.len(), 8);
        assert!(!q.contains(&2) && !q.contains(&7));
        let mut sorted = q.clone();
        sorted.sort();
        assert_eq!(sorted, vec![0, 1, 3, 4, 5, 6, 8, 9]);
    }

    #[test]
    fn empty_queue_when_everything_skipped() {
        let skip: HashSet<i32> = (0..5).collect();
        assert!(build_queue(5, 0, SlideshowOrder::Sequential, &skip).is_empty());
        assert!(build_queue(5, 0, SlideshowOrder::Random, &skip).is_empty());
        assert!(build_queue(0, 0, SlideshowOrder::Sequential, &no_skip()).is_empty());
    }

    #[test]
    fn start_fails_on_empty_queue() {
        let mut ss = Slideshow::new();
        let skip: HashSet<i32> = (0..3).collect();
        assert!(!ss.start(3, 0, &skip));
        assert!(!ss.is_running());
    }

    #[test]
    fn full_pass_sequential_without_repeat() {
        let mut ss = Slideshow::new();
        assert!(ss.start(5, 3, &no_skip()));
        // Очередь [3,4,0,1,2]: автопереходы дают 4,0,1,2 — затем стоп.
        assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Show(4)));
        assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Show(0)));
        assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Show(1)));
        assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Show(2)));
        assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Finished));
        assert!(!ss.is_running(), "после Finished контроллер остановлен");
    }

    #[test]
    fn repeat_rebuilds_queue_from_current() {
        let mut ss = Slideshow::new();
        ss.set_repeat(true);
        assert!(ss.start(5, 3, &no_skip()));
        // Полный проход до конца очереди.
        for expected in [4, 0, 1, 2] {
            assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Show(expected)));
        }
        // Новый проход: очередь строится от текущего (2) → следующий 3.
        assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Show(3)));
        assert!(ss.is_running(), "с повтором слайдшоу продолжается");
    }

    #[test]
    fn repeat_single_item_loops_forever() {
        // Единственный элемент с повтором: показываем его снова (очередь
        // из одного элемента перестраивается, Show того же индекса).
        let mut ss = Slideshow::new();
        ss.set_repeat(true);
        assert!(ss.start(1, 0, &no_skip()));
        assert_eq!(ss.auto_advance(1, &no_skip()), Some(Step::Show(0)));
        assert_eq!(ss.auto_advance(1, &no_skip()), Some(Step::Show(0)));
    }

    #[test]
    fn hold_blocks_auto_and_manual_arrow_unblocks() {
        let mut ss = Slideshow::new();
        assert!(ss.start(5, 0, &no_skip()));
        assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Show(1)));
        // Loop-анимация заблокировала автопереход.
        ss.set_hold(true);
        assert_eq!(ss.auto_advance(5, &no_skip()), None);
        // Ручная стрелка снимает блокировку и продолжает очередь.
        assert_eq!(ss.manual_step(1, 5, &no_skip()), Some(Step::Show(2)));
        assert!(!ss.is_hold());
        // Автопереход снова работает.
        assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Show(3)));
    }

    #[test]
    fn anim_events_drive_transitions() {
        let mut ss = Slideshow::new();
        assert!(ss.start(5, 0, &no_skip()));
        // Переход на анимированный элемент: ждём событие вместо таймера.
        ss.set_anim_wait(true);
        assert_eq!(ss.auto_advance(5, &no_skip()), None);
        // Static (кадров ≤ 1) → показ по таймеру.
        assert_eq!(ss.on_anim_event(AnimEvent::Static, 5, &no_skip()), None);
        assert!(!ss.is_anim_wait());
        assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Show(1)));
        // Hold (loop) → блокировка автоперехода.
        ss.set_anim_wait(true);
        assert_eq!(ss.on_anim_event(AnimEvent::Hold, 5, &no_skip()), None);
        assert!(ss.is_hold());
        assert_eq!(ss.auto_advance(5, &no_skip()), None);
        // Ручная стрелка: блокировка снята, очередь продолжается.
        assert_eq!(ss.manual_step(1, 5, &no_skip()), Some(Step::Show(2)));
        // Finished (конец без loop) → автоматический переход к следующему.
        ss.set_anim_wait(true);
        assert_eq!(
            ss.on_anim_event(AnimEvent::Finished, 5, &no_skip()),
            Some(Step::Show(3))
        );
        assert!(!ss.is_hold() && !ss.is_anim_wait());
    }

    #[test]
    fn finished_while_paused_waits_for_resume() {
        let mut ss = Slideshow::new();
        assert!(ss.start(5, 0, &no_skip()));
        ss.set_paused(true);
        // Анимация доиграла на паузе слайдшоу: НЕ переходим — по resume
        // UI запланирует таймер (последний кадр «досматривается»).
        assert_eq!(ss.on_anim_event(AnimEvent::Finished, 5, &no_skip()), None);
        assert!(!ss.is_anim_wait());
        // Пауза блокирует автопереход…
        assert_eq!(ss.auto_advance(5, &no_skip()), None);
        // …но ручные стрелки работают.
        assert_eq!(ss.manual_step(1, 5, &no_skip()), Some(Step::Show(1)));
        // Resume: автопереходы снова идут.
        ss.set_paused(false);
        assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Show(2)));
    }

    #[test]
    fn manual_prev_walks_back_and_wraps_with_repeat() {
        let mut ss = Slideshow::new();
        assert!(ss.start(5, 2, &no_skip())); // очередь [2,3,4,0,1]
                                             // На первом элементе без повтора — стоп.
        assert_eq!(ss.manual_step(-1, 5, &no_skip()), None);
        // Вперёд и честный возврат назад.
        assert_eq!(ss.manual_step(1, 5, &no_skip()), Some(Step::Show(3)));
        assert_eq!(ss.manual_step(-1, 5, &no_skip()), Some(Step::Show(2)));
        // С повтором назад заворачивает в конец очереди.
        ss.set_repeat(true);
        assert_eq!(ss.manual_step(-1, 5, &no_skip()), Some(Step::Show(1)));
    }

    #[test]
    fn favorites_only_queue_walks_favorite_items() {
        // Источник «только избранные»: skip = все, кроме избранных {2,4}.
        let skip: HashSet<i32> = (0..5).filter(|i| *i != 2 && *i != 4).collect();
        let mut ss = Slideshow::new();
        assert!(ss.start(5, 2, &skip)); // очередь [2, 4]
        assert_eq!(ss.auto_advance(5, &skip), Some(Step::Show(4)));
        // Без повтора — стоп после последнего избранного.
        assert_eq!(ss.auto_advance(5, &skip), Some(Step::Finished));
        assert!(!ss.is_running());
    }

    #[test]
    fn start_with_excluded_current_shows_first_allowed_next() {
        // Текущий (4) не избран при источнике «только ♥» (избраны 0..2):
        // очередь [0,1,2], текущий «виртуально перед» ней — первый шаг
        // показывает queue[0], не пропуская его.
        let skip: HashSet<i32> = [3, 4].into_iter().collect();
        let mut ss = Slideshow::new();
        assert!(ss.start(5, 4, &skip));
        assert_eq!(ss.auto_advance(5, &skip), Some(Step::Show(0)));
        assert_eq!(ss.auto_advance(5, &skip), Some(Step::Show(1)));
    }

    #[test]
    fn rebuild_queue_keeps_current_first() {
        // Смена порядка «на лету»: очередь перестраивается от текущего.
        let mut ss = Slideshow::new();
        assert!(ss.start(5, 0, &no_skip()));
        assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Show(1)));
        ss.set_order(SlideshowOrder::Random);
        assert!(ss.rebuild_queue(1, 5, &no_skip()));
        // Текущий (1) — первый в новой очереди; шаг даёт ДРУГОЙ элемент.
        let next = ss.auto_advance(5, &no_skip());
        assert_ne!(next, Some(Step::Show(1)));
        assert_ne!(next, Some(Step::Finished));
    }

    #[test]
    fn rebuild_queue_empty_stops_slideshow() {
        // Включили «только ♥», но избранное пусто → очередь пустая,
        // rebuild возвращает false — UI останавливает слайдшоу.
        let mut ss = Slideshow::new();
        assert!(ss.start(5, 0, &no_skip()));
        ss.set_favorites_only(true);
        let all: HashSet<i32> = (0..5).collect();
        assert!(!ss.rebuild_queue(0, 5, &all));
    }

    #[test]
    fn any_favorite_empty_means_none() {
        // 0.7.1 — «только ♥» при пустом избранном: ни один путь текущего
        // списка не отмечен → режим включать нельзя (тост + откат флага).
        use crate::core::ports::FavoritesStore as _;
        let fav = MemoryFavorites::new();
        let paths = [std::path::Path::new("a.jpg"), std::path::Path::new("b.jpg")];
        assert!(!any_favorite(paths, |p| fav.is_favorite(p)));
    }

    #[test]
    fn any_favorite_detects_single_favorite() {
        // 0.7.1 — хотя бы один избранный путь есть → режим «только ♥»
        // включается, очередь строится по избранному.
        use crate::core::ports::FavoritesStore as _;
        let fav = MemoryFavorites::new();
        assert!(fav.toggle(std::path::Path::new("b.jpg")));
        let paths = [std::path::Path::new("a.jpg"), std::path::Path::new("b.jpg")];
        assert!(any_favorite(paths, |p| fav.is_favorite(p)));
    }

    #[test]
    fn favorites_only_exit_after_last_unfavorite_keeps_running() {
        // 0.7.1 — сняли последний ♥ в режиме «только ♥»: rebuild даёт
        // пустую очередь (false). UI-реакция: выход из режима (флаг
        // false) + rebuild по обычному skip — слайдшоу продолжается,
        // панель не исчезает («тупика» больше нет).
        let mut ss = Slideshow::new();
        // Избран только 2 → skip-фильтр «только ♥» прячет остальные.
        let skip_fav: HashSet<i32> = (0..5).filter(|i| *i != 2).collect();
        ss.set_favorites_only(true);
        assert!(ss.start(5, 2, &skip_fav)); // очередь [2]
                                            // Сняли ♥ с 2 → в режиме «только ♥» очередь пуста.
        let skip_after: HashSet<i32> = (0..5).collect();
        assert!(!ss.rebuild_queue(2, 5, &skip_after));
        // UI-выход из режима: флаг false + очередь по ВСЕМ фото.
        ss.set_favorites_only(false);
        assert!(ss.rebuild_queue(2, 5, &no_skip()));
        assert!(ss.is_running(), "слайдшоу продолжает обычную очередь");
        assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Show(3)));
    }

    #[test]
    fn resync_to_index_in_and_out_of_queue() {
        let mut ss = Slideshow::new();
        assert!(ss.start(5, 0, &no_skip())); // очередь [0,1,2,3,4]
        assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Show(1)));
        // Авто-скип увёл на 3: индекс в очереди — встаём на его позицию.
        ss.resync_to(3, 5, &no_skip());
        assert_eq!(ss.auto_advance(5, &no_skip()), Some(Step::Show(4)));
        // Скип увёл на исключённый фильтром (2 скрыт): очередь строится
        // от него заново — следующий шаг показывает его соседа по очереди.
        let skip: HashSet<i32> = [2].into_iter().collect();
        ss.resync_to(2, 5, &skip);
        assert_eq!(ss.auto_advance(5, &skip), Some(Step::Show(3)));
    }

    #[test]
    fn random_passes_are_fresh_permutations() {
        // Требование: random строится ЗАНОВО на каждый проход. Два вызова
        // дают разные перестановки хвоста (совпадение 1/9! практически
        // невозможно; тест вероятностный, но устойчивый).
        let q1 = build_queue(10, 0, SlideshowOrder::Random, &no_skip());
        let q2 = build_queue(10, 0, SlideshowOrder::Random, &no_skip());
        assert_eq!(q1[0], 0);
        assert_eq!(q2[0], 0);
        assert_ne!(q1, q2, "порядок должен строиться заново");
    }

    #[test]
    fn interval_setter_clamps() {
        let mut ss = Slideshow::new();
        ss.set_interval(999);
        assert_eq!(ss.interval(), Duration::from_secs(100));
        ss.set_interval(1);
        assert_eq!(ss.interval(), Duration::from_secs(2));
        ss.set_interval(30);
        assert_eq!(ss.interval(), Duration::from_secs(30));
    }

    #[test]
    fn anim_event_codes_roundtrip() {
        assert_eq!(AnimEvent::Static.code(), 0);
        assert_eq!(AnimEvent::Hold.code(), 1);
        assert_eq!(AnimEvent::Finished.code(), 2);
        for code in 0..3 {
            assert_eq!(AnimEvent::from_code(code).code(), code);
        }
        // Мусор → Static (безопасный дефолт).
        assert_eq!(AnimEvent::from_code(42), AnimEvent::Static);
    }
}
