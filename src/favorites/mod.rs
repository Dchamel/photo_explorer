//! Персистентное хранилище избранного (этап 2 «Слайдшоу + избранное»).
//!
//! Реализация порта [`crate::core::ports::FavoritesStore`] поверх JSON-файла
//! `%LOCALAPPDATA%/photo_explorer/favorites.json` — рядом с сессиями и
//! настройками (приватные данные пользователя, в репозиторий не попадают).
//!
//! Требования заказчика:
//! * атомарная запись: временный файл `favorites.json.tmp` + rename —
//!   обрыв питания/крэш не оставляет наполовину записанный JSON;
//! * уникальность по НОРМАЛИЗОВАННОМУ абсолютному пути (`C:/a/./b.jpg` и
//!   `C:\a\b.jpg` — одна и та же запись);
//! * порядок записей СОХРАНЯЕТСЯ (Vec, не Map): экран «Избранное» и слайдшоу
//!   идут в порядке добавления;
//! * модель [`FavoriteItem`]: абсолютный путь + `added_at` (unix-время);
//! * недоступные файлы НЕ удаляются автоматически — только ручная команда
//!   [`JsonFavoritesStore::prune_missing`] (кнопка «Удалить отсутствующие»),
//!   возвращающая число удалённых.
//!
//! Загрузка — ОДИН раз при старте приложения ([`JsonFavoritesStore::new`]);
//! каждое изменение (toggle/prune) сразу сохраняется на диск. Ошибки диска
//! при toggle не фатальны (логируем, состояние в памяти живо) — ♥ не должен
//! ронять просмотрщик; `prune_missing` честно возвращает `Err`.
//!
//! In-memory заглушка [`crate::ui::slideshow::MemoryFavorites`] (этап 1)
//! остаётся в коде для тестов слайдшоу — здесь живёт настоящая реализация.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::core::ports::FavoritesStore;

/// Ошибки хранилища избранного.
#[derive(Debug, thiserror::Error)]
pub enum FavoritesError {
    /// Ошибка ввода-вывода (чтение/запись favorites.json).
    #[error("ошибка ввода-вывода избранного: {0}")]
    IoError(String),
    /// JSON повреждён / не соответствует формату (при сохранении).
    #[error("избранное повреждено (невалидный JSON): {0}")]
    Corrupted(String),
}

/// Запись об избранном фото.
///
/// Путь хранится НОРМАЛИЗОВАННЫМ абсолютным (см. [`normalize_path`]) —
/// уникальность и сравнение работают независимо от разделителей и `.`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FavoriteItem {
    /// Абсолютный нормализованный путь к файлу.
    pub path: PathBuf,
    /// Unix-время добавления в избранное (секунды).
    pub added_at: u64,
}

/// Формат favorites.json: объект с единственным полем `items` (расширяемо).
/// Порядок элементов вектора = порядок добавления (сохраняется на диске).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct FavoritesFile {
    /// serde(default): файл без поля/с лишними полями читается как пустой.
    #[serde(default)]
    items: Vec<FavoriteItem>,
}

/// Нормализация пути без обращения к диску: канонические компоненты,
/// `.` выбрасывается, разделители приводятся к системным.
/// Чистая функция — легко тестировать. `..` НЕ разворачивается (файл может
/// не существовать; пути в избранном — абсолютные, `..` в них не бывает).
pub fn normalize_path(path: &Path) -> PathBuf {
    path.components().collect()
}

/// Текущее unix-время в секундах (0 при переводе системных часов до эпохи).
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Персистентное хранилище избранного поверх JSON-файла.
///
/// `RefCell` — внутренняя изменяемость без `unsafe`: хранилище живёт в
/// UI-потоке (единственный писатель), reentrancy в контракте порта нет.
#[derive(Debug)]
pub struct JsonFavoritesStore {
    /// Путь к favorites.json (в %LOCALAPPDATA%/photo_explorer).
    path: PathBuf,
    /// Записи в порядке добавления; правится в UI-потоке, пишется на диск.
    items: RefCell<Vec<FavoriteItem>>,
}

impl JsonFavoritesStore {
    /// Создаёт хранилище и ЗАГРУЖАЕТ файл один раз (при старте приложения).
    /// Нет файла → пусто; битый JSON → пусто + warn в лог (файл будет
    /// перезаписан при первом изменении — ручное восстановление не нужно).
    pub fn new(path: PathBuf) -> Self {
        let items = Self::load(&path);
        Self {
            path,
            items: RefCell::new(items),
        }
    }

    /// Читает favorites.json; ошибки не фатальны — начинаем с пустого.
    /// Дедуп по нормализованному пути (файл могли править руками): первая
    /// запись выигрывает, порядок выживших сохраняется.
    fn load(path: &Path) -> Vec<FavoriteItem> {
        if !path.exists() {
            log::info!("favorites: файла нет — избранное пусто");
            return Vec::new();
        }
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                log::warn!("favorites: не удалось прочитать {}: {e}", path.display());
                return Vec::new();
            }
        };
        match serde_json::from_str::<FavoritesFile>(&text) {
            Ok(file) => {
                let mut seen: HashSet<PathBuf> = HashSet::new();
                let items: Vec<FavoriteItem> = file
                    .items
                    .into_iter()
                    .filter(|it| seen.insert(normalize_path(&it.path)))
                    .collect();
                log::info!("favorites: загружено {} записей", items.len());
                items
            }
            Err(e) => {
                log::warn!(
                    "favorites: файл битый ({e}) — начинаю с пустого; перезапишется при первом изменении"
                );
                Vec::new()
            }
        }
    }

    /// Атомарно сохраняет текущие записи: сериализация → tmp → rename
    /// (паттерн JsonSessionStore). Вызывать БЕЗ активного borrow items.
    fn persist(&self) -> Result<(), FavoritesError> {
        let text = serde_json::to_string_pretty(&FavoritesFile {
            items: self.items.borrow().clone(),
        })
        .map_err(|e| FavoritesError::Corrupted(format!("сериализация favorites.json: {e}")))?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| FavoritesError::IoError(format!("создание папки избранного: {e}")))?;
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, &text)
            .map_err(|e| FavoritesError::IoError(format!("запись favorites.json.tmp: {e}")))?;
        std::fs::rename(&tmp, &self.path)
            .map_err(|e| FavoritesError::IoError(format!("переименование favorites.json: {e}")))?;
        Ok(())
    }

    /// Все записи в порядке добавления (модель экрана «Избранное»).
    pub fn items(&self) -> Vec<FavoriteItem> {
        self.items.borrow().clone()
    }

    /// Ручная чистка (кнопка «Удалить отсутствующие»): убирает записи,
    /// чьи файлы больше не существуют, и сохраняет файл. Возвращает, сколько
    /// удалено. Автоматически НЕ вызывается никогда — только явное действие
    /// пользователя (требование: недоступные файлы не исчезают сами).
    pub fn prune_missing(&self) -> Result<usize, FavoritesError> {
        let removed = {
            let mut items = self.items.borrow_mut();
            let before = items.len();
            items.retain(|it| it.path.exists());
            before - items.len()
        };
        if removed > 0 {
            self.persist()?;
        }
        Ok(removed)
    }
}

impl FavoritesStore for JsonFavoritesStore {
    fn is_favorite(&self, path: &Path) -> bool {
        let norm = normalize_path(path);
        self.items.borrow().iter().any(|it| it.path == norm)
    }

    fn toggle(&self, path: &Path) -> bool {
        let norm = normalize_path(path);
        let now_fav = {
            let mut items = self.items.borrow_mut();
            match items.iter().position(|it| it.path == norm) {
                Some(pos) => {
                    items.remove(pos);
                    false
                }
                None => {
                    items.push(FavoriteItem {
                        path: norm,
                        added_at: now_unix(),
                    });
                    true
                }
            }
        }; // borrow_mut освобождён — persist может взять borrow
        if let Err(e) = self.persist() {
            // ♥ не должен ронять просмотрщик: данные в памяти живы,
            // на диск не сохранилось — честно логируем.
            log::error!(
                "favorites: не удалось сохранить {}: {e}",
                self.path.display()
            );
        }
        now_fav
    }

    fn favorites(&self) -> Vec<PathBuf> {
        self.items
            .borrow()
            .iter()
            .map(|it| it.path.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Уникальный временный каталог (паттерн tests/session_tests.rs).
    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("photo_explorer_{prefix}_{stamp}"));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn favorites_path(dir: &Path) -> PathBuf {
        dir.join("favorites.json")
    }

    #[test]
    fn normalize_dots_and_separators() {
        // `.` выбрасывается, прямые слэши → системные разделители.
        let a = normalize_path(Path::new("C:/photos/./cat.jpg"));
        let b = normalize_path(Path::new(r"C:\photos\cat.jpg"));
        assert_eq!(a, b);
        assert_eq!(a, PathBuf::from(r"C:\photos\cat.jpg"));
        // Уже нормализованный путь не меняется.
        let c = PathBuf::from(r"C:\photos\cat.jpg");
        assert_eq!(normalize_path(&c), c);
    }

    #[test]
    fn toggle_adds_and_removes() {
        let dir = unique_temp_dir("fav_toggle");
        let store = JsonFavoritesStore::new(favorites_path(&dir));
        let p = Path::new(r"C:\photos\cat.jpg");

        assert!(!store.is_favorite(p));
        assert!(store.toggle(p), "первый toggle — добавил");
        assert!(store.is_favorite(p));
        assert!(!store.toggle(p), "второй toggle — снял");
        assert!(!store.is_favorite(p));
        assert!(store.favorites().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toggle_unique_by_normalized_path() {
        let dir = unique_temp_dir("fav_unique");
        let store = JsonFavoritesStore::new(favorites_path(&dir));

        assert!(store.toggle(Path::new("C:/photos/./cat.jpg")));
        // Тот же файл другими разделителями/с `.`` — НЕ вторая запись:
        // toggle находит существующую и СНЯЛ отметку.
        assert!(!store.toggle(Path::new(r"C:\photos\cat.jpg")));
        assert!(store.favorites().is_empty(), "дубля не появилось");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn order_of_favorites_preserved() {
        let dir = unique_temp_dir("fav_order");
        let store = JsonFavoritesStore::new(favorites_path(&dir));
        let a = PathBuf::from(r"C:\photos\a.jpg");
        let b = PathBuf::from(r"C:\photos\b.jpg");
        let c = PathBuf::from(r"C:\photos\c.jpg");

        store.toggle(&a);
        store.toggle(&b);
        store.toggle(&c);
        assert_eq!(
            store.favorites(),
            vec![a.clone(), b.clone(), c.clone()],
            "порядок добавления"
        );

        // Удаление из середины не ломает порядок остальных.
        store.toggle(&b);
        assert_eq!(store.favorites(), vec![a, c]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn added_at_is_unix_time_and_monotonic() {
        let dir = unique_temp_dir("fav_time");
        let store = JsonFavoritesStore::new(favorites_path(&dir));

        store.toggle(Path::new(r"C:\photos\a.jpg"));
        std::thread::sleep(std::time::Duration::from_millis(1100));
        store.toggle(Path::new(r"C:\photos\b.jpg"));

        let items = store.items();
        assert_eq!(items.len(), 2);
        assert!(items[0].added_at > 0, "unix-время добавления");
        assert!(
            items[1].added_at > items[0].added_at,
            "вторая запись добавлена позже"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persistence_roundtrip_through_file() {
        let dir = unique_temp_dir("fav_roundtrip");
        let path = favorites_path(&dir);

        // Первый «запуск приложения»: добавили два фото.
        let store1 = JsonFavoritesStore::new(path.clone());
        assert!(store1.toggle(Path::new(r"C:\photos\cat.jpg")));
        assert!(store1.toggle(Path::new(r"C:\photos\dog.jpg")));

        // Второй «запуск»: новый экземпляр читает тот же файл.
        let store2 = JsonFavoritesStore::new(path);
        assert!(store2.is_favorite(Path::new(r"C:\photos\cat.jpg")));
        assert!(store2.is_favorite(Path::new(r"C:\photos\dog.jpg")));
        assert!(!store2.is_favorite(Path::new(r"C:\photos\owl.jpg")));
        assert_eq!(store2.favorites().len(), 2);
        // Порядок пережил запись/чтение.
        assert_eq!(store2.favorites()[0], PathBuf::from(r"C:\photos\cat.jpg"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_starts_empty() {
        let dir = unique_temp_dir("fav_missing_file");
        let store = JsonFavoritesStore::new(favorites_path(&dir));
        assert!(store.favorites().is_empty());
        assert!(!store.is_favorite(Path::new(r"C:\x.jpg")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupted_json_starts_empty() {
        let dir = unique_temp_dir("fav_corrupted");
        let path = favorites_path(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Мусор вместо JSON.
        std::fs::write(&path, "{ не json !!!").unwrap();
        let store = JsonFavoritesStore::new(path.clone());
        assert!(
            store.favorites().is_empty(),
            "битый файл → пусто, без паники"
        );

        // Первое изменение перезаписывает битый файл валидным JSON.
        assert!(store.toggle(Path::new(r"C:\photos\cat.jpg")));
        let store2 = JsonFavoritesStore::new(path);
        assert_eq!(store2.favorites().len(), 1, "файл починился записью");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_leaves_no_tmp_file() {
        let dir = unique_temp_dir("fav_atomic");
        let path = favorites_path(&dir);
        let store = JsonFavoritesStore::new(path.clone());

        store.toggle(Path::new(r"C:\photos\cat.jpg"));

        // Временный файл исчез после rename, основной — валидный JSON.
        assert!(!path.with_extension("json.tmp").exists(), "tmp не остался");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(serde_json::from_str::<FavoritesFile>(&text).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_missing_removes_only_missing() {
        let dir = unique_temp_dir("fav_prune");
        std::fs::create_dir_all(&dir).unwrap();
        // Реальный файл на диске.
        let existing = dir.join("exists.jpg");
        std::fs::write(&existing, b"fake").unwrap();
        let ghost = dir.join("ghost.jpg");

        let store = JsonFavoritesStore::new(favorites_path(&dir));
        store.toggle(&existing);
        store.toggle(&ghost);
        assert_eq!(store.favorites().len(), 2);

        // Prune: удалилась ТОЛЬКО запись-призрак, существующая осталась.
        assert_eq!(store.prune_missing().unwrap(), 1);
        assert_eq!(store.favorites(), vec![existing.clone()]);

        // Повторный prune — нечего удалять.
        assert_eq!(store.prune_missing().unwrap(), 0);
        assert_eq!(store.favorites().len(), 1);

        // Файл на диске не тронут (чистим только СПИСОК избранного).
        assert!(existing.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_result_survives_restart() {
        let dir = unique_temp_dir("fav_prune_restart");
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("exists.jpg");
        std::fs::write(&existing, b"fake").unwrap();
        let path = favorites_path(&dir);

        let store1 = JsonFavoritesStore::new(path.clone());
        store1.toggle(&existing);
        store1.toggle(&dir.join("ghost.jpg"));
        assert_eq!(store1.prune_missing().unwrap(), 1);

        // Перезапуск: prune пережил запись в файл.
        let store2 = JsonFavoritesStore::new(path);
        assert_eq!(store2.favorites(), vec![existing]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_dedups_hand_edited_file() {
        let dir = unique_temp_dir("fav_dedup");
        std::fs::create_dir_all(&dir).unwrap();
        let path = favorites_path(&dir);
        // Файл «правили руками»: один и тот же путь дважды в разных записях.
        let text = serde_json::json!({
            "items": [
                { "path": "C:\\photos\\cat.jpg", "added_at": 100 },
                { "path": "C:/photos/./cat.jpg", "added_at": 200 },
                { "path": "C:\\photos\\dog.jpg", "added_at": 300 },
            ]
        })
        .to_string();
        std::fs::write(&path, text).unwrap();

        let store = JsonFavoritesStore::new(path);
        let items = store.items();
        assert_eq!(items.len(), 2, "дубль схлопнулся");
        assert_eq!(items[0].path, PathBuf::from(r"C:\photos\cat.jpg"));
        assert_eq!(items[0].added_at, 100, "первая запись выигрывает");
        assert_eq!(items[1].path, PathBuf::from(r"C:\photos\dog.jpg"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
