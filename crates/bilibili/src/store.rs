use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("读取 {path} 失败：{source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{path} 格式异常：{source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("写入 {path} 失败：{source}")]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("删除 {path} 失败：{source}")]
    Remove {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

pub fn data_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("RIGILI_DATA_DIR") {
        return Some(PathBuf::from(dir));
    }

    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
        })?;

    Some(base.join("rigili"))
}

/// Reads `dir/name` as JSON, or `None` when the file does not exist.
///
/// A file that no longer parses is moved aside as `{name}.bad` so it stays
/// available for inspection while the caller falls back to its defaults.
pub fn load_json<T: DeserializeOwned>(dir: &Path, name: &str) -> Result<Option<T>, Error> {
    let path = dir.join(name);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(Error::Read { path, source }),
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => Ok(Some(value)),
        Err(source) => {
            report_unreadable(&path, &source, quarantine(&path));
            Err(Error::Json { path, source })
        }
    }
}

fn report_unreadable(path: &Path, source: &serde_json::Error, backup: Option<PathBuf>) {
    match backup {
        Some(backup) => eprintln!(
            "failed to parse {}: {source}; moved it to {}",
            path.display(),
            backup.display()
        ),
        None => eprintln!("failed to parse {}: {source}", path.display()),
    }
}

fn quarantine(path: &Path) -> Option<PathBuf> {
    let mut index = 0;
    loop {
        let backup = backup_path(path, index);
        if backup.exists() {
            index += 1;
            continue;
        }
        return match fs::rename(path, &backup) {
            Ok(()) => Some(backup),
            Err(error) => {
                eprintln!("failed to move unreadable {}: {error}", path.display());
                None
            }
        };
    }
}

fn backup_path(path: &Path, index: usize) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".bad");
    if index > 0 {
        name.push(format!(".{index}"));
    }
    PathBuf::from(name)
}

/// Writes pretty JSON that only the current user can read.
///
/// For settings and secrets, whose contents should stay easy to inspect and
/// repair without exposing them to other accounts on the machine.
pub fn save_private<T: Serialize>(dir: &Path, name: &str, value: &T) -> Result<(), Error> {
    save(dir, name, value, true)
}

/// Writes compact JSON with default permissions.
///
/// For disposable caches, which can be large and are not sensitive.
pub fn save_cache<T: Serialize>(dir: &Path, name: &str, value: &T) -> Result<(), Error> {
    save(dir, name, value, false)
}

fn save<T: Serialize>(dir: &Path, name: &str, value: &T, private: bool) -> Result<(), Error> {
    let path = dir.join(name);
    let bytes = if private {
        serde_json::to_vec_pretty(value)
    } else {
        serde_json::to_vec(value)
    }
    .map_err(|source| Error::Json {
        path: path.clone(),
        source,
    })?;

    let tmp = dir.join(format!("{name}.tmp"));
    let written = (|| -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let mut file = fs::File::create(&tmp)?;
        if private {
            restrict_owner(&file)?;
        }
        file.write_all(&bytes)?;
        file.sync_all()
    })();
    if let Err(source) = written {
        let _ = fs::remove_file(&tmp);
        return Err(Error::Write { path, source });
    }
    fs::rename(&tmp, &path).map_err(|source| Error::Write { path, source })
}

pub fn remove_file(dir: &Path, name: &str) -> Result<(), Error> {
    let path = dir.join(name);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(Error::Remove { path, source }),
    }
}

#[cfg(unix)]
fn restrict_owner(file: &fs::File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn restrict_owner(_: &fs::File) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{Error, load_json, remove_file, save_cache, save_private};

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rigili-store-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn round_trips_a_file() {
        let dir = temp_dir("round-trip");
        let value = vec!["a".to_owned(), "b".to_owned()];
        save_private(&dir, "config.json", &value).expect("save");
        assert_eq!(
            load_json::<Vec<String>>(&dir, "config.json").expect("load"),
            Some(value)
        );
        assert!(!dir.join("config.json.tmp").exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_file_is_not_an_error() {
        let dir = temp_dir("missing");
        assert_eq!(
            load_json::<Vec<String>>(&dir, "missing.json").expect("load"),
            None
        );
        remove_file(&dir, "missing.json").expect("remove");
    }

    #[test]
    fn backs_up_corrupt_json() {
        let dir = temp_dir("corrupt");
        fs::create_dir_all(&dir).expect("create dir");
        let original = "{";
        fs::write(dir.join("broken.json"), original).expect("write");
        assert!(matches!(
            load_json::<Vec<String>>(&dir, "broken.json"),
            Err(Error::Json { .. })
        ));
        assert!(!dir.join("broken.json").exists());
        assert_eq!(
            fs::read_to_string(dir.join("broken.json.bad")).expect("read backup"),
            original
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn keeps_earlier_backups() {
        let dir = temp_dir("corrupt-again");
        fs::create_dir_all(&dir).expect("create dir");
        fs::write(dir.join("broken.json.bad"), "older").expect("write older");
        fs::write(dir.join("broken.json"), "{").expect("write broken");
        assert!(load_json::<Vec<String>>(&dir, "broken.json").is_err());
        assert_eq!(
            fs::read_to_string(dir.join("broken.json.bad")).expect("read older"),
            "older"
        );
        assert_eq!(
            fs::read_to_string(dir.join("broken.json.bad.1")).expect("read newer"),
            "{"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn caches_are_compact() {
        let dir = temp_dir("cache");
        save_cache(&dir, "cache.json", &vec![1, 2, 3]).expect("save");
        assert_eq!(
            fs::read_to_string(dir.join("cache.json")).expect("read"),
            "[1,2,3]"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn private_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("private");
        save_private(&dir, "secret.json", &vec![1]).expect("save");
        let mode = fs::metadata(dir.join("secret.json"))
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        fs::remove_dir_all(&dir).ok();
    }
}
