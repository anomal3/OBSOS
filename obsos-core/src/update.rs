//! Самообновление раздачи для Windows: проверка последнего релиза
//! github.com/anomal3/OBSOS, загрузка архива, сверка SHA-256 с суммой,
//! которую публикует GitHub, установка поверх программы и перезапуск.
//!
//! Работающий `obsos.exe` и его библиотеки перезаписать нельзя, но можно
//! переименовать: старые файлы получают суффикс `.old`, новые встают на их
//! место; при ошибке всё возвращается. `.old` удаляются при следующем запуске.
//!
//! Только для распакованного архива раздачи (рядом с программой есть папка
//! `licenses`): сборку разработчика (`target\release`) не трогаем.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use browser_sync::json::{self, Value};
use browser_sync::remote::{Http, Request};

use crate::i18n::t;

const REPO: &str = "anomal3/OBSOS";
const CHECK_EVERY: Duration = Duration::from_secs(12 * 60 * 60);

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// Нечего показывать (не проверяли, последняя версия или «Позже»).
    Idle,
    Available { version: String, url: String, sha256: String },
    Downloading { version: String, got: u64, total: Option<u64> },
    /// Новые файлы на месте, нужен перезапуск.
    Ready { version: String },
    Failed(String),
}

struct Shared {
    state: Mutex<State>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

static SHARED: OnceLock<Shared> = OnceLock::new();
static ENABLED: AtomicBool = AtomicBool::new(true);
static RESTART: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);

/// Папка программы, если это раздача, которую можно обновлять.
fn install_dir() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    (dir.join("licenses").is_dir() && dir.join("NOTICE.md").is_file()).then_some(dir)
}

fn set(state: State) {
    if let Some(shared) = SHARED.get() {
        *shared.state.lock().unwrap() = state;
        if let Some(wake) = &shared.wake {
            wake();
        }
    }
}

/// Что показать в оболочке.
pub fn state() -> State {
    SHARED.get().map(|s| s.state.lock().unwrap().clone()).unwrap_or(State::Idle)
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Запуск фоновой проверки (один раз при старте браузера).
pub fn start(enabled: bool, wake: Option<Arc<dyn Fn() + Send + Sync>>) {
    set_enabled(enabled);
    let Some(dir) = install_dir() else { return };
    if SHARED.set(Shared { state: Mutex::new(State::Idle), wake }).is_err() {
        return;
    }
    let _ = std::thread::Builder::new().name("obsos-update".into()).spawn(move || {
        remove_old(&dir);
        std::thread::sleep(Duration::from_secs(15));
        loop {
            if ENABLED.load(Ordering::Relaxed) && state() == State::Idle && !BUSY.load(Ordering::Relaxed) {
                match check() {
                    Ok(Some(found)) => {
                        set(found);
                        // OBSOS_UPDATE_AUTO=1 — ставить без кнопки (проверки).
                        if std::env::var("OBSOS_UPDATE_AUTO").is_ok_and(|v| v == "1") {
                            install();
                        }
                    },
                    Ok(None) => {},
                    Err(e) => println!("browser: update check: {e}"),
                }
            }
            std::thread::sleep(CHECK_EVERY);
        }
    });
}

/// «Позже»: до следующего запуска не напоминать.
pub fn dismiss() {
    if !BUSY.load(Ordering::Relaxed) {
        if let Some(shared) = SHARED.get() {
            *shared.state.lock().unwrap() = State::Idle;
        }
        // Без новой проверки до перезапуска: поток спит 12 часов.
    }
}

/// Номер версии `v1.2.3` → [1, 2, 3].
fn parse_version(text: &str) -> Option<Vec<u64>> {
    let text = text.trim().trim_start_matches('v');
    let parts: Option<Vec<u64>> = text.split('.').map(|p| p.parse().ok()).collect();
    parts.filter(|p| !p.is_empty())
}

pub fn newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

fn check() -> Result<Option<State>, String> {
    let request = Request::new("GET", &format!("https://api.github.com/repos/{REPO}/releases/latest"))
        .header("User-Agent", "OBSOS")
        .header("Accept", "application/vnd.github+json");
    let response = crate::net::Client.send(&request)?;
    if response.status != 200 {
        return Err(crate::tf!("GitHub ответил {}", "GitHub returned {}", response.status));
    }
    let release = json::parse(&String::from_utf8_lossy(&response.body)).map_err(|e| crate::tf!("ответ GitHub: {e:?}", "GitHub response: {e:?}"))?;
    let tag = release.str_field("tag_name").ok_or(t("нет tag_name", "no tag_name"))?;
    // OBSOS_UPDATE_CURRENT — выдать себя за другую версию (проверка обновления).
    let current = std::env::var("OBSOS_UPDATE_CURRENT").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string());
    let current = current.as_str();
    println!("browser: update check: latest {tag}, running {current}");
    if !newer(tag, current) {
        return Ok(None);
    }
    let version = tag.trim_start_matches('v').to_string();
    let want = format!("OBSOS-{version}-windows-x64.zip");
    let assets = match release.get("assets") {
        Some(Value::Arr(items)) => items.clone(),
        _ => Vec::new(),
    };
    let asset = assets.iter().find(|a| a.str_field("name") == Some(want.as_str())).ok_or(crate::tf!("в релизе нет {want}", "release has no {want}"))?;
    let url = asset.str_field("browser_download_url").ok_or(t("нет адреса загрузки", "no download URL"))?;
    if !url.starts_with(&format!("https://github.com/{REPO}/releases/download/")) {
        return Err(t("адрес загрузки не из релизов репозитория", "download URL is not from the repository releases").to_string());
    }
    // Без суммы от GitHub не ставим.
    let sha256 = asset.str_field("digest").and_then(|d| d.strip_prefix("sha256:")).ok_or(t("GitHub не дал SHA-256 архива", "GitHub did not provide the archive SHA-256"))?;
    Ok(Some(State::Available { version, url: url.to_string(), sha256: sha256.to_ascii_lowercase() }))
}

/// «Обновить»: загрузка и установка в фоне.
pub fn install() {
    let State::Available { version, url, sha256 } = state() else { return };
    let Some(dir) = install_dir() else { return };
    if BUSY.swap(true, Ordering::Relaxed) {
        return;
    }
    let _ = std::thread::Builder::new().name("obsos-update-install".into()).spawn(move || {
        let result = download_and_install(&dir, &version, &url, &sha256);
        BUSY.store(false, Ordering::Relaxed);
        match result {
            Ok(()) => {
                println!("browser: update {version} installed");
                set(State::Ready { version });
            },
            Err(e) => {
                println!("browser: update {version} failed: {e}");
                set(State::Failed(e));
            },
        }
    });
}

fn download_and_install(dir: &Path, version: &str, url: &str, sha256: &str) -> Result<(), String> {
    let work = std::env::temp_dir().join(format!("obsos-update-{version}"));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| format!("{}: {e}", work.display()))?;
    let zip = work.join("update.zip");
    let opened = crate::net::open(url, None, None)?;
    if opened.status != 200 {
        return Err(crate::tf!("сервер ответил {}", "server returned {}", opened.status));
    }
    let cancel = AtomicBool::new(false);
    let v = version.to_string();
    let (_, got_sha) = opened.save(&zip, &|got, total| set(State::Downloading { version: v.clone(), got, total }), &cancel)?;
    if !got_sha.eq_ignore_ascii_case(sha256) {
        let _ = std::fs::remove_dir_all(&work);
        return Err(t("контрольная сумма архива не совпала — обновление не установлено", "archive checksum mismatch — update not installed").to_string());
    }
    let unpacked = work.join("files");
    std::fs::create_dir_all(&unpacked).map_err(|e| e.to_string())?;
    unzip(&zip, &unpacked)?;
    // В архиве — одна папка `OBSOS-<версия>-windows-x64`.
    let root = unpacked.join(format!("OBSOS-{version}-windows-x64"));
    if !root.join("obsos.exe").is_file() {
        return Err(t("в архиве нет obsos.exe", "obsos.exe not found in the archive").to_string());
    }
    replace_files(&root, dir)?;
    let _ = std::fs::remove_dir_all(&work);
    Ok(())
}

#[cfg(windows)]
fn unzip(zip: &Path, into: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    // tar из Windows 10 и новее понимает zip.
    let tar = std::env::var_os("SystemRoot").map(|r| PathBuf::from(r).join("System32").join("tar.exe")).unwrap_or_else(|| PathBuf::from("tar.exe"));
    let status = std::process::Command::new(tar)
        .arg("-xf")
        .arg(zip)
        .arg("-C")
        .arg(into)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .status()
        .map_err(|e| format!("tar: {e}"))?;
    if status.success() { Ok(()) } else { Err(crate::tf!("распаковка архива: {status}", "unpacking archive: {status}")) }
}

#[cfg(not(windows))]
fn unzip(_zip: &Path, _into: &Path) -> Result<(), String> {
    Err(t("только Windows", "Windows only").to_string())
}

fn old_name(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".old");
    PathBuf::from(name)
}

fn files_under(root: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();
        if path.is_dir() {
            files_under(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

/// Новые файлы на место старых; при ошибке всё возвращается.
fn replace_files(from: &Path, dir: &Path) -> Result<(), String> {
    let mut files = Vec::new();
    files_under(from, &mut files).map_err(|e| e.to_string())?;
    // (куда, был ли старый файл)
    let mut done: Vec<(PathBuf, bool)> = Vec::new();
    let mut result = Ok(());
    for file in &files {
        let rel = file.strip_prefix(from).map_err(|e| e.to_string())?;
        let target = dir.join(rel);
        let step = (|| -> Result<bool, String> {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            let existed = target.exists();
            if existed {
                let old = old_name(&target);
                let _ = std::fs::remove_file(&old);
                std::fs::rename(&target, &old).map_err(|e| format!("{}: {e}", target.display()))?;
            }
            if let Err(e) = std::fs::copy(file, &target) {
                if existed {
                    let _ = std::fs::rename(old_name(&target), &target);
                }
                return Err(format!("{}: {e}", target.display()));
            }
            Ok(existed)
        })();
        match step {
            Ok(existed) => done.push((target, existed)),
            Err(e) => {
                result = Err(e);
                break;
            },
        }
    }
    if result.is_err() {
        for (target, existed) in done.iter().rev() {
            let _ = std::fs::remove_file(target);
            if *existed {
                let _ = std::fs::rename(old_name(target), target);
            }
        }
    }
    result
}

/// Остатки прошлого обновления.
fn remove_old(dir: &Path) {
    let mut files = Vec::new();
    if files_under(dir, &mut files).is_ok() {
        for f in files.iter().filter(|f| f.extension().is_some_and(|e| e == "old")) {
            let _ = std::fs::remove_file(f);
        }
    }
}

/// «Перезапустить»: оболочка закрывается как обычно, на выходе запускается
/// новая программа с тем же профилем.
pub fn request_restart() {
    RESTART.store(true, Ordering::Relaxed);
}

pub fn restart_if_requested() {
    if !RESTART.load(Ordering::Relaxed) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let mut args = Vec::new();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        if a == "--profile" {
            if let Some(p) = it.next() {
                args.push(a);
                args.push(p);
            }
        }
    }
    let _ = std::process::Command::new(exe).args(args).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(newer("v0.2.0", "0.1.2"));
        assert!(newer("v0.10.0", "0.9.9"));
        assert!(!newer("v0.2.0", "0.2.0"));
        assert!(!newer("v0.1.9", "0.2.0"));
        assert!(!newer("latest", "0.2.0"));
    }

    #[test]
    fn replace_and_roll_back() {
        let base = std::env::temp_dir().join(format!("obsos-update-test-{}", std::process::id()));
        let (from, to) = (base.join("new"), base.join("app"));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(from.join("sub")).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join("a.txt"), "new a").unwrap();
        std::fs::write(from.join("sub").join("b.txt"), "new b").unwrap();
        std::fs::write(to.join("a.txt"), "old a").unwrap();
        replace_files(&from, &to).unwrap();
        assert_eq!(std::fs::read_to_string(to.join("a.txt")).unwrap(), "new a");
        assert_eq!(std::fs::read_to_string(to.join("sub").join("b.txt")).unwrap(), "new b");
        assert_eq!(std::fs::read_to_string(to.join("a.txt.old")).unwrap(), "old a");
        remove_old(&to);
        assert!(!to.join("a.txt.old").exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
