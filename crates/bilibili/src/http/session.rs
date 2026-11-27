use std::{
    collections::BTreeMap,
    io,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::store;

const FILE_NAME: &str = "session.json";
const VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("读取会话失败：{0}")]
    Read(#[source] io::Error),
    #[error("写入会话失败：{0}")]
    Write(#[source] io::Error),
    #[error("会话格式异常：{0}")]
    Format(#[from] serde_json::Error),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Session {
    version: u32,
    cookies: BTreeMap<String, String>,
    saved_at: u64,
}

impl Session {
    pub fn new(cookies: BTreeMap<String, String>) -> Self {
        Self {
            version: VERSION,
            cookies,
            saved_at: unix_timestamp(),
        }
    }

    pub fn cookies(&self) -> &BTreeMap<String, String> {
        &self.cookies
    }

    pub fn load(dir: &Path) -> Result<Option<Self>, SessionError> {
        store::load_json(dir, FILE_NAME).map_err(SessionError::from)
    }

    pub fn save(&self, dir: &Path) -> Result<(), SessionError> {
        store::save_private(dir, FILE_NAME, self).map_err(SessionError::from)
    }

    pub fn clear(dir: &Path) -> Result<(), SessionError> {
        store::remove_file(dir, FILE_NAME).map_err(SessionError::from)
    }
}

impl From<store::Error> for SessionError {
    fn from(error: store::Error) -> Self {
        match error {
            store::Error::Read { source, .. } => Self::Read(source),
            store::Error::Write { source, .. } => Self::Write(source),
            store::Error::Json { source, .. } => Self::Format(source),
            store::Error::Remove { source, .. } => Self::Write(source),
        }
    }
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, fs, path::PathBuf};

    use super::{Session, SessionError};

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rigili-session-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn cookies() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("SESSDATA".to_string(), "session".to_string()),
            ("bili_jct".to_string(), "csrf".to_string()),
        ])
    }

    #[test]
    fn saves_loads_and_clears_a_session() {
        let dir = temp_dir("roundtrip");
        Session::new(cookies()).save(&dir).expect("save");

        let loaded = Session::load(&dir).expect("load").expect("session");
        assert_eq!(loaded.cookies(), &cookies());

        Session::clear(&dir).expect("clear");
        assert!(Session::load(&dir).expect("load").is_none());
        Session::clear(&dir).expect("clear again");

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ignores_missing_and_rejects_malformed_files() {
        let dir = temp_dir("missing");
        assert!(Session::load(&dir).expect("load").is_none());

        fs::write(dir.join("session.json"), b"not json").expect("write");
        assert!(matches!(Session::load(&dir), Err(SessionError::Format(_))));

        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn writes_a_private_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("permissions");
        Session::new(cookies()).save(&dir).expect("save");

        let mode = fs::metadata(dir.join("session.json"))
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        fs::remove_dir_all(&dir).ok();
    }
}
