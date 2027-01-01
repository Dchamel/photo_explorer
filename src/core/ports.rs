//! Порты (трейты-абстракции) ядра.
//!
//! Порт описывает ЧТО нужно уметь, но не КАК.
//! Реализация (КАК) находится в адаптерах: `scanner`, `thumbnails`, `security`.

use std::path::{Path, PathBuf};

use thiserror::Error;

use super::models::{Photo, ScanMode, Session, SessionSummary, Thumbnail};

/// Ошибки, возникающие при сканировании.
#[derive(Debug, Error)]
pub enum ScanError {
    /// Указанный путь не существует.
    #[error("указанный путь не существует: {0}")]
    PathNotFound(PathBuf),
    /// Указанный путь существует, но не является папкой.
    #[error("указанный путь не является папкой: {0}")]
    NotADirectory(PathBuf),
    /// Ошибка обхода файловой системы.
    #[error("ошибка обхода файловой системы: {0}")]
    WalkFailed(String),
}

/// Порт сканера фотографий.
///
/// Реализация — [`crate::scanner::FileSystemScanner`].
pub trait PhotoScanner {
    /// Сканирует файловую систему согласно `mode` и возвращает список фото.
    fn scan(&self, mode: &ScanMode) -> Result<Vec<Photo>, ScanError>;
}

/// Ошибки, возникающие при работе с миниатюрами.
#[derive(Debug, Error)]
pub enum ThumbnailError {
    /// Не удалось декодировать исходное изображение.
    #[error("не удалось декодировать изображение: {0}")]
    DecodeFailed(String),
    /// Не удалось изменить размер изображения.
    #[error("не удалось изменить размер: {0}")]
    ResizeFailed(String),
    /// Не удалось закодировать миниатюру для кэша.
    #[error("не удалось закодировать миниатюру: {0}")]
    EncodeFailed(String),
    /// Ошибка ввода-вывода (чтение/запись файла или кэша).
    #[error("ошибка ввода-вывода: {0}")]
    IoError(String),
}

/// Порт поставщика миниатюр.
///
/// Реализация — [`crate::thumbnails::FileSystemThumbnailProvider`].
pub trait ThumbnailProvider {
    /// Возвращает миниатюру для одного фото.
    fn thumbnail(&self, photo: &Photo) -> Result<Thumbnail, ThumbnailError>;

    /// Возвращает миниатюры для списка фото (параллельно, через `rayon`).
    ///
    /// Порядок результата совпадает с порядком входного списка.
    fn thumbnails(&self, photos: &[Photo]) -> Vec<Result<Thumbnail, ThumbnailError>>;
}

/// Ошибки, возникающие при аутентификации и защите доступа.
#[derive(Debug, Error)]
pub enum SecurityError {
    /// PIN не задан (попытка проверить, когда хеш не установлен).
    #[error("PIN не задан")]
    PinNotSet,
    /// PIN неверен.
    #[error("PIN неверен")]
    PinMismatch,
    /// Ошибка вычисления/проверки хеша Argon2.
    #[error("ошибка хеширования PIN: {0}")]
    HashError(String),
    /// Ошибка ввода-вывода (чтение/запись хранилища PIN).
    #[error("ошибка ввода-вывода: {0}")]
    IoError(String),
    /// Биометрия недоступна (нет сканера / не настроена / не Windows).
    #[error("биометрия недоступна: {0}")]
    BiometricUnavailable(String),
    /// Биометрия отклонена пользователем или прервана.
    #[error("биометрия отклонена: {0}")]
    BiometricDenied(String),
}

/// Результат попытки аутентификации.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthOutcome {
    /// Доступ разрешён.
    Granted,
    /// Доступ отклонён (неверный PIN / отказ биометрии).
    Denied,
}

/// Порт аутентификатора: проверка PIN и биометрии.
///
/// Реализация — [`crate::security::SecurityService`].
pub trait Authenticator {
    /// Задать PIN (сохраняется только хеш Argon2, никогда сам PIN).
    fn set_pin(&self, pin: &str) -> Result<(), SecurityError>;

    /// Проверить PIN. Возвращает [`AuthOutcome::Granted`] или [`AuthOutcome::Denied`].
    fn verify_pin(&self, pin: &str) -> Result<AuthOutcome, SecurityError>;

    /// Установлен ли PIN (есть ли сохранённый хеш).
    fn has_pin(&self) -> bool;

    /// Запросить биометрию (Windows Hello). Возвращает Granted/Denied или ошибку,
    /// если биометрия недоступна.
    fn authenticate_biometric(&self) -> Result<AuthOutcome, SecurityError>;
}

/// Порт наблюдателя блокировки сессии Windows.
///
/// Реализация — [`crate::security::WindowsSessionLockWatcher`] (только на Windows).
pub trait SessionLockWatcher {
    /// Запустить наблюдение. `on_lock` вызывается при блокировке сессии (Win+L),
    /// `on_unlock` — при разблокировке.
    ///
    /// Блокирует текущий поток до остановки наблюдения.
    fn watch<F>(&self, on_lock: F, on_unlock: F) -> Result<(), SecurityError>
    where
        F: Fn() + Send + 'static;
}

/// Ошибки сессионного хранилища (4.7 «Проекты и недавние»).
#[derive(Debug, Error)]
pub enum SessionError {
    /// Ошибка ввода-вывода (чтение/запись JSON хранилища).
    #[error("ошибка ввода-вывода сессии: {0}")]
    IoError(String),
    /// JSON повреждён / не соответствует формату.
    #[error("сессия повреждена (невалидный JSON): {0}")]
    Corrupted(String),
    /// Сессия с таким id не найдена.
    #[error("сессия не найдена: {0}")]
    NotFound(String),
}

/// Порт хранилища избранного (этап «Слайдшоу + избранное»).
///
/// Контракт: пометить/снять фото, проверить отметку, получить список.
/// Этап 1 (слайдшоу) использовал временную in-memory заглушку в UI-слое;
/// этап 2 подменил её персистентным хранилищем
/// [`crate::favorites::JsonFavoritesStore`] (JSON рядом с сессиями),
/// не меняя этот порт — по принципу Hexagonal ядро не знает о хранении.
/// Заглушка [`crate::ui::slideshow::MemoryFavorites`] осталась для тестов.
pub trait FavoritesStore {
    /// Фото в избранном?
    fn is_favorite(&self, path: &Path) -> bool;

    /// Переключить отметку избранного. Возвращает НОВОЕ состояние
    /// (true = добавлено, false = снято).
    fn toggle(&self, path: &Path) -> bool;

    /// Все избранные пути (порядок не гарантирован).
    fn favorites(&self) -> Vec<PathBuf>;
}

/// Порт сессионного хранилища (4.7 «Проекты и недавние»).
///
/// Хранит результаты сканов папок: один раз отсканировали — при повторном
/// входе открываем мгновенно из хранилища, если папка не менялась (fingerprint).
///
/// Реализация — [`crate::session::JsonSessionStore`] (JSON-файлы на диске).
pub trait SessionStore {
    /// Лёгкий список всех сессий (для стартового экрана, без списков файлов).
    fn summaries(&self) -> Result<Vec<SessionSummary>, SessionError>;

    /// Полная сессия по id (список фото для мгновенного открытия).
    fn load(&self, id: &str) -> Result<Session, SessionError>;

    /// Сохранить/обновить сессию (upsert). Также обновляет summaries.
    fn save(&self, session: &Session) -> Result<(), SessionError>;

    /// Удалить сессию по id.
    fn delete(&self, id: &str) -> Result<(), SessionError>;

    /// Найти сессию по пути папки и режиму скана (для «открывали раньше?»).
    fn find_by_folder(&self, folder: &Path, mode: &str) -> Result<Option<Session>, SessionError>;
}
