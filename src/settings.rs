//! Глобальные настройки приложения (4.6c, Фаза 2).
//!
//! Отличие от настроек проекта (nav_mode в сессии): эти настройки —
//! про ЖЕЛЕЗО (ядра/батарея), а не про конкретную коллекцию фото,
//! поэтому они ГЛОБАЛЬНЫЕ и живут отдельно от сессий:
//! `%LOCALAPPDATA%/photo_explorer/settings.json`.
//!
//! «Ультра-скорость» (по умолчанию ВЫКЛ) — тяжёлые фото (4K+)
//! декодируются/ресайзятся на N ядрах через fast_image_resize + rayon.
//! Выключена — один поток, как раньше: бережёт батарею ноутбука
//! (i5-1235U — энергоэффективный 15-ваттный чип, все ядра под
//! нагрузкой греют его и жгут заряд).
//!
//! Воркер-поток читает настройки через атомики (Arc<AtomicBool> /
//! Arc<AtomicUsize>) — без мьютексов и без гонок: UI пишет, воркер
//! читает на каждом декоде, актуальность мгновенная.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

// 0.7.0 — настройки слайдшоу используют те же константы, что и контроллер
// (единый источник правды: кламп 2..100 и дефолт 5 сек — из slideshow).
use crate::ui::slideshow::{clamp_interval, INTERVAL_DEFAULT_SECS};

/// Глобальные настройки в памяти: обёртки-атомики для доступа из
/// воркер-потока без блокировок. UI-поток меняет значения через
/// `store()` (сохранение на диск + запись в атомики).
pub struct GlobalSettings {
    /// «Ультра-скорость» включена?
    pub ultra_speed: AtomicBool,
    /// Сколько ядер использовать при включённой «Ультра-скорости».
    /// 0 = «половина ядер» (значение по умолчанию вычисляется при загрузке).
    pub threads: AtomicUsize,
    /// 4.6c-fix3 — «Детальная статистика в логах» (вкладка «Отладка»):
    /// под флагом воркер пишет число реально задействованных полос rayon
    /// и прочие замеры. ВЫКЛ по умолчанию у всех — обычному пользователю
    /// детальный лог не нужен (чисто отладочный инструмент).
    /// 4.8 — заменяется выбором уровня логов (см. log_level), оставлен
    /// для чтения старых файлов настроек; UI больше его не показывает.
    pub debug_stats: AtomicBool,
    /// 4.8 — уровень подробности лога: 0 «Важное» (Error/Warn),
    /// 1 «Обычный» (+Info — ход работы), 2 «Подробный» (+Debug/Trace —
    /// покадровый [ANIM], [CONC]-детали). Лог пишется ВСЕГДА; уровень
    /// регулирует только подробность. По умолчанию 1 — обычный.
    pub log_level: AtomicU8,
    /// 4.7a — «Зациклить анимацию» (GIF/WEBP/APNG): ВКЛ — проигрывать
    /// по кругу (как в браузерах, по умолчанию); ВЫКЛ — один проход,
    /// стоп на последнем кадре. Глобальная настройка (про поведение
    /// просмотра, не про конкретный проект); поток-аниматор читает её
    /// на каждом проходе — смена применяется сразу.
    pub loop_animation: AtomicBool,
    /// 0.7.0 — интервал слайдшоу, сек (2..100, кламп при загрузке от
    /// мусора в файле). Переживает перезапуск (замечание заказчика);
    /// временное состояние (running/paused/hold) НЕ сохраняется.
    pub slideshow_interval: AtomicU8,
    /// 0.7.0 — порядок слайдшоу: true = random (свежая перестановка на
    /// каждый проход), false = sequential.
    pub slideshow_random: AtomicBool,
    /// 0.7.0 — повтор очереди слайдшоу (после последнего — новый проход).
    pub slideshow_repeat: AtomicBool,
}

impl GlobalSettings {
    /// Значения по умолчанию: ВЫКЛ + половина ядер системы.
    /// Половина — компромисс заказчика: заметно быстрее одного ядра,
    /// но не захватывает весь процессор целиком.
    pub fn new() -> Self {
        let threads = default_threads();
        Self {
            ultra_speed: AtomicBool::new(false),
            threads: AtomicUsize::new(threads),
            debug_stats: AtomicBool::new(false),
            // 4.7a — цикл по умолчанию: естественное поведение просмотрщика.
            loop_animation: AtomicBool::new(true),
            // 4.8 — «Обычный» по умолчанию: ключевые события и ход
            // работы видны, покадровая трассировка — нет.
            log_level: AtomicU8::new(1),
            // 0.7.0 — слайдшоу: 5 сек, sequential, без повтора.
            slideshow_interval: AtomicU8::new(INTERVAL_DEFAULT_SECS as u8),
            slideshow_random: AtomicBool::new(false),
            slideshow_repeat: AtomicBool::new(false),
        }
    }

    /// Текущие значения кортежем (удобно для UI и логов).
    pub fn snapshot(&self) -> (bool, usize) {
        (
            self.ultra_speed.load(Ordering::Relaxed),
            self.threads.load(Ordering::Relaxed),
        )
    }

    /// 4.6c-fix3 — детальная статистика включена? (вкладка «Отладка»).
    pub fn debug_stats_on(&self) -> bool {
        self.debug_stats.load(Ordering::Relaxed)
    }

    /// 4.7a — зациклить анимацию? (глобальная настройка просмотра).
    pub fn loop_animation_on(&self) -> bool {
        self.loop_animation.load(Ordering::Relaxed)
    }
}

impl Default for GlobalSettings {
    fn default() -> Self {
        Self::new()
    }
}

/// Половина логических ядер системы, минимум 1 (i5-1235U: 10/2 = 5).
fn default_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get() / 2)
        .unwrap_or(1)
        .max(1)
}

/// Путь к файлу настроек: %LOCALAPPDATA%/photo_explorer/settings.json
/// (рядом с сессиями — приватные данные пользователя, в репозиторий
/// и программу не попадают).
fn settings_path() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("photo_explorer")
        .join("settings.json")
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SettingsFile {
    ultra_speed: bool,
    threads: usize,
    /// 4.6c-fix3 — отсутствует в старых файлах → serde default (false).
    #[serde(default)]
    debug_stats: bool,
    /// 4.7a — отсутствует в старых файлах → serde default (true, цикл).
    #[serde(default = "default_loop_animation")]
    loop_animation: bool,
    /// 4.8 — отсутствует в старых файлах → serde default (1, обычный).
    #[serde(default = "default_log_level")]
    log_level: u8,
    /// 0.7.0 — отсутствует в старых файлах → serde default (5 сек).
    /// Тип i64, НЕ u8: мусор в файле (например, 999) не должен ронять
    /// разбор ВСЕГО файла — кламп 2..100 делается при применении.
    #[serde(default = "default_slideshow_interval")]
    slideshow_interval: i64,
    /// 0.7.0 — отсутствует в старых файлах → serde default (sequential).
    #[serde(default)]
    slideshow_random: bool,
    /// 0.7.0 — отсутствует в старых файлах → serde default (без повтора).
    #[serde(default)]
    slideshow_repeat: bool,
}

/// 4.8 — уровень логов по умолчанию для serde («Обычный»).
fn default_log_level() -> u8 {
    1
}

/// 4.7a — значение loop_animation по умолчанию для serde (цикл ВКЛ).
fn default_loop_animation() -> bool {
    true
}

/// 0.7.0 — интервал слайдшоу по умолчанию для serde (5 сек).
fn default_slideshow_interval() -> i64 {
    INTERVAL_DEFAULT_SECS as i64
}

/// Разбор текста настроек в структуру (выделено из [`load`] для тестов:
/// не трогает реальный файл на диске). Битый JSON → None (значения по
/// умолчанию). 0.7.0 — поля слайдшоу отсутствуют в старых файлах и
/// добираются serde(default) — backwards-compatible.
fn parse_settings(text: &str) -> Option<SettingsFile> {
    serde_json::from_str::<SettingsFile>(text).ok()
}

/// Загрузить настройки с диска (или значения по умолчанию, если файла
/// нет/битый). Возвращает GlobalSettings с применёнными значениями.
pub fn load() -> GlobalSettings {
    let settings = GlobalSettings::new();
    let path = settings_path();
    let file = std::fs::read_to_string(&path);
    match file {
        Ok(text) => match parse_settings(&text) {
            Some(f) => {
                settings.ultra_speed.store(f.ultra_speed, Ordering::Relaxed);
                settings.threads.store(f.threads.max(1), Ordering::Relaxed);
                settings.debug_stats.store(f.debug_stats, Ordering::Relaxed);
                settings
                    .loop_animation
                    .store(f.loop_animation, Ordering::Relaxed);
                // 4.8 — уровень логов (кламп 0..2 от мусора в файле).
                settings
                    .log_level
                    .store(f.log_level.min(2), Ordering::Relaxed);
                // 0.7.0 — слайдшоу: кламп интервала 2..100 от мусора в файле.
                let ss_interval =
                    clamp_interval(f.slideshow_interval.clamp(0, i32::MAX as i64) as i32) as u8;
                settings
                    .slideshow_interval
                    .store(ss_interval, Ordering::Relaxed);
                settings
                    .slideshow_random
                    .store(f.slideshow_random, Ordering::Relaxed);
                settings
                    .slideshow_repeat
                    .store(f.slideshow_repeat, Ordering::Relaxed);
                log::info!(
                    "settings: загружены (ultra_speed={}, threads={}, debug_stats={}, loop_animation={}, log_level={}, slideshow: {} сек, random={}, repeat={})",
                    f.ultra_speed,
                    f.threads.max(1),
                    f.debug_stats,
                    f.loop_animation,
                    f.log_level.min(2),
                    ss_interval,
                    f.slideshow_random,
                    f.slideshow_repeat
                );
            }
            None => {
                log::warn!("settings: файл битый, беру значения по умолчанию");
            }
        },
        Err(_) => {
            log::info!("settings: файла нет, значения по умолчанию (ultra_speed=false)");
        }
    }
    settings
}

/// Сохранить настройки на диск. Ошибки не фатальны (настройки — не
/// критичные данные), логируем и продолжаем.
pub fn store(settings: &GlobalSettings) {
    let (ultra_speed, threads) = settings.snapshot();
    let file = SettingsFile {
        ultra_speed,
        threads,
        debug_stats: settings.debug_stats_on(),
        loop_animation: settings.loop_animation_on(),
        // 4.8 — уровень подробности лога.
        log_level: settings.log_level.load(Ordering::Relaxed),
        // 0.7.0 — настройки слайдшоу (кламп интервала — защита от мусора).
        slideshow_interval: clamp_interval(
            settings.slideshow_interval.load(Ordering::Relaxed) as i32
        ) as i64,
        slideshow_random: settings.slideshow_random.load(Ordering::Relaxed),
        slideshow_repeat: settings.slideshow_repeat.load(Ordering::Relaxed),
    };
    let path = settings_path();
    // Создаём каталог, если его ещё нет (первый запуск).
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            log::error!("settings: не создать каталог {}: {e}", path.display());
            return;
        }
    }
    match serde_json::to_string_pretty(&file) {
        Ok(text) => {
            if let Err(e) = std::fs::write(&path, text) {
                log::error!("settings: не удалось сохранить {}: {e}", path.display());
            }
        }
        Err(e) => log::error!("settings: не удалось сериализовать: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_threads_at_least_one() {
        let t = default_threads();
        assert!(t >= 1);
    }

    #[test]
    fn defaults_are_conservative() {
        let s = GlobalSettings::new();
        // Ультра-скорость ВЫКЛ по умолчанию — бережём батарею.
        assert!(!s.ultra_speed.load(Ordering::Relaxed));
        // Детальная статистика ВЫКЛ по умолчанию — тихий лог у всех.
        assert!(!s.debug_stats_on());
        // Анимация ЗАЦИКЛЕНА по умолчанию — как в браузерах.
        assert!(s.loop_animation_on());
        let (_, threads) = s.snapshot();
        assert!(threads >= 1);
    }

    /// 0.7.0 — дефолты слайдшоу: 5 сек, sequential, без повтора.
    #[test]
    fn slideshow_defaults_are_conservative() {
        let s = GlobalSettings::new();
        assert_eq!(
            s.slideshow_interval.load(Ordering::Relaxed),
            INTERVAL_DEFAULT_SECS as u8
        );
        assert!(!s.slideshow_random.load(Ordering::Relaxed));
        assert!(!s.slideshow_repeat.load(Ordering::Relaxed));
    }

    /// 0.7.0 — СТАРЫЙ settings.json (без новых полей) читается:
    /// serde(default) добирает 5 сек / sequential / без повтора.
    #[test]
    fn slideshow_fields_default_for_old_json() {
        let f = parse_settings(r#"{"ultra_speed":true,"threads":4}"#).expect("старый JSON валиден");
        assert_eq!(f.slideshow_interval, INTERVAL_DEFAULT_SECS as i64);
        assert!(!f.slideshow_random);
        assert!(!f.slideshow_repeat);
    }

    /// 0.7.0 — НОВЫЙ settings.json с полями слайдшоу читается как есть.
    #[test]
    fn slideshow_fields_parse_from_new_json() {
        let f = parse_settings(
            r#"{"ultra_speed":false,"threads":2,"slideshow_interval":42,"slideshow_random":true,"slideshow_repeat":true}"#,
        )
        .expect("новый JSON валиден");
        assert_eq!(f.slideshow_interval, 42);
        assert!(f.slideshow_random);
        assert!(f.slideshow_repeat);
    }

    /// 0.7.0 — мусор за пределами 2..100 клампится при ПРИМЕНЕНИИ
    /// (load/store пишут в атомики через clamp_interval).
    #[test]
    fn slideshow_interval_clamped_on_apply() {
        let f = parse_settings(r#"{"ultra_speed":false,"threads":1,"slideshow_interval":999}"#)
            .unwrap();
        assert_eq!(clamp_interval(f.slideshow_interval as i32), 100);
        let f =
            parse_settings(r#"{"ultra_speed":false,"threads":1,"slideshow_interval":0}"#).unwrap();
        assert_eq!(clamp_interval(f.slideshow_interval as i32), 2);
    }

    /// 0.7.0 — сериализация/разбор без потерь (roundtrip).
    #[test]
    fn settings_file_serialization_roundtrip() {
        let f = SettingsFile {
            ultra_speed: true,
            threads: 4,
            debug_stats: false,
            loop_animation: false,
            log_level: 2,
            slideshow_interval: 33,
            slideshow_random: true,
            slideshow_repeat: true,
        };
        let text = serde_json::to_string(&f).expect("сериализация");
        let back = parse_settings(&text).expect("обратный разбор");
        assert_eq!(back.slideshow_interval, 33);
        assert!(back.slideshow_random && back.slideshow_repeat);
        assert_eq!(back.log_level, 2);
    }
}
