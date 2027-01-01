//! Интеграционные тесты персистентного хранилища избранного (этап 2
//! «Слайдшоу + избранное»).
//!
//! Проверяют порт [`FavoritesStore`] через реализацию
//! [`JsonFavoritesStore`] на РЕАЛЬНОМ файле в temp-каталоге: полный цикл
//! «toggle → файл на диске → новый экземпляр читает» (roundtrip), порядок,
//! уникальность, prune, атомарность записи и устойчивость к битому JSON.
//!
//! Юнит-тесты деталей (нормализация, added_at, дедуп при загрузке) —
//! в src/favorites/mod.rs; здесь — сквозные сценарии «как приложение».

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use photo_explorer::core::ports::FavoritesStore;
use photo_explorer::favorites::JsonFavoritesStore;

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let n = DIR_COUNTER.fetch_add(1, Ordering::SeqCst);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("photo_explorer_{prefix}_{stamp}_{n}"))
}

fn favorites_file(dir: &Path) -> PathBuf {
    dir.join("favorites.json")
}

#[test]
fn toggle_persists_across_store_instances() {
    let dir = unique_temp_dir("fav_it_persist");
    let _ = fs::remove_dir_all(&dir);
    let file = favorites_file(&dir);

    // «Запуск 1»: добавили два фото через ♥ в просмотрщике.
    let store1 = JsonFavoritesStore::new(file.clone());
    assert!(store1.toggle(Path::new(r"C:\photos\cat.jpg")));
    assert!(store1.toggle(Path::new(r"C:\photos\dog.jpg")));

    // Файл реально появился на диске.
    assert!(file.exists(), "toggle сразу пишет на диск");

    // «Запуск 2» (перезапуск приложения): новый экземпляр читает файл.
    let store2 = JsonFavoritesStore::new(file.clone());
    assert!(store2.is_favorite(Path::new(r"C:\photos\cat.jpg")));
    assert!(store2.is_favorite(Path::new(r"C:\photos\dog.jpg")));
    assert_eq!(store2.favorites().len(), 2);

    // «Запуск 2»: сняли отметку — файл на диске обновился.
    assert!(!store2.toggle(Path::new(r"C:\photos\cat.jpg")));
    let store3 = JsonFavoritesStore::new(file);
    assert!(!store3.is_favorite(Path::new(r"C:\photos\cat.jpg")));
    assert!(store3.is_favorite(Path::new(r"C:\photos\dog.jpg")));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn order_and_uniqueness_survive_file_roundtrip() {
    let dir = unique_temp_dir("fav_it_order");
    let _ = fs::remove_dir_all(&dir);
    let file = favorites_file(&dir);

    let store = JsonFavoritesStore::new(file.clone());
    let a = PathBuf::from(r"C:\photos\a.jpg");
    let b = PathBuf::from(r"C:\photos\b.jpg");
    let c = PathBuf::from(r"C:\photos\c.jpg");
    store.toggle(&a);
    store.toggle(&b);
    store.toggle(&c);
    // «Дубль» другим написанием — это ТОТ ЖЕ файл: toggle не плодит вторую
    // запись, а честно переключает отметку b (снял).
    assert!(!store.toggle(Path::new("C:/photos/./b.jpg")));

    // Перезапуск: порядок добавления сохранён, дублей нет (b снят — его
    // нет в списке, a и c на своих местах).
    let store2 = JsonFavoritesStore::new(file);
    let favs = store2.favorites();
    assert_eq!(favs, vec![a, c], "порядок и уникальность через файл");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn prune_missing_roundtrip_with_real_files() {
    let dir = unique_temp_dir("fav_it_prune");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let file = favorites_file(&dir);

    // Реальные файлы на диске + один «пропавший» путь.
    let keep1 = dir.join("keep1.jpg");
    let keep2 = dir.join("keep2.jpg");
    fs::write(&keep1, b"img1").unwrap();
    fs::write(&keep2, b"img2").unwrap();
    let ghost = dir.join("ghost.jpg");

    let store = JsonFavoritesStore::new(file.clone());
    store.toggle(&keep1);
    store.toggle(&ghost);
    store.toggle(&keep2);
    assert_eq!(store.favorites().len(), 3);

    // Кнопка «Удалить отсутствующие»: убран ровно призрак.
    assert_eq!(store.prune_missing().unwrap(), 1);

    // Перезапуск: результат prune на диске, порядок выживших сохранён.
    let store2 = JsonFavoritesStore::new(file);
    assert_eq!(store2.favorites(), vec![keep1.clone(), keep2.clone()]);

    // Файлы на диске prune не трогает (чистится только список).
    assert!(keep1.exists() && keep2.exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn file_is_valid_json_and_no_tmp_left_behind() {
    let dir = unique_temp_dir("fav_it_atomic");
    let _ = fs::remove_dir_all(&dir);
    let file = favorites_file(&dir);

    let store = JsonFavoritesStore::new(file.clone());
    store.toggle(Path::new(r"C:\photos\cat.jpg"));
    store.toggle(Path::new(r"C:\photos\dog.jpg"));

    // Атомарная запись: временного файла не осталось.
    assert!(!file.with_extension("json.tmp").exists());
    // Содержимое — валидный JSON ожидаемой структуры.
    let text = fs::read_to_string(&file).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&text).expect("валидный JSON");
    let items = parsed["items"].as_array().expect("поле items");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["path"], r"C:\photos\cat.jpg");
    assert!(items[0]["added_at"].as_u64().unwrap() > 0);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn corrupted_file_recovers_after_rewrite() {
    let dir = unique_temp_dir("fav_it_corrupted");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let file = favorites_file(&dir);

    // «Запуск 1»: нормальная работа.
    let store = JsonFavoritesStore::new(file.clone());
    store.toggle(Path::new(r"C:\photos\cat.jpg"));

    // Файл побился (обрыв записи/внешнее вмешательство).
    fs::write(&file, "{{{ битый json").unwrap();

    // «Запуск 2»: битый файл → пусто, без паники.
    let store2 = JsonFavoritesStore::new(file.clone());
    assert!(store2.favorites().is_empty());

    // Первое изменение перезаписывает битый файл валидным JSON.
    assert!(store2.toggle(Path::new(r"C:\photos\dog.jpg")));
    let store3 = JsonFavoritesStore::new(file);
    assert_eq!(store3.favorites().len(), 1);
    assert!(store3.is_favorite(Path::new(r"C:\photos\dog.jpg")));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn missing_file_and_empty_dir_start_clean() {
    let dir = unique_temp_dir("fav_it_empty");
    let _ = fs::remove_dir_all(&dir);

    // Файла нет (первый запуск) — пусто, toggle создаёт и папку, и файл.
    let file = favorites_file(&dir);
    let store = JsonFavoritesStore::new(file.clone());
    assert!(store.favorites().is_empty());
    assert!(store.toggle(Path::new(r"C:\photos\cat.jpg")));
    assert!(file.exists(), "каталог создан автоматически");

    let _ = fs::remove_dir_all(&dir);
}
