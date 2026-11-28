use std::sync::OnceLock;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::util::{log, random_hex_string};

/// JCE 1080p 通道设备身份（Python 20261125 新增）。
/// 与 Python 版一致：guid 为 32 位小写 hex、tag20 为大写 UUID4、tag29 为 36 位小写 hex，
/// 持久化到 `<data_dir>/jce-state.json`，启动时加载，加载失败则生成新身份。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JceIdentity {
    #[serde(default = "default_schema_version")]
    pub schema_version: i32,
    pub guid: String,
    pub tag20: String,
    pub tag29: String,
}

fn default_schema_version() -> i32 {
    1
}

pub fn default_jce_identity() -> JceIdentity {
    JceIdentity {
        schema_version: 1,
        guid: random_hex_string(32).to_lowercase(),
        tag20: uuid::Uuid::new_v4().to_string().to_uppercase(),
        tag29: random_hex_string(36).to_lowercase(),
    }
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// 对齐 Python `_JCE_HEX32_RE` / `_JCE_UUID4_RE` / `_JCE_HEX36_RE` 校验。
pub fn is_valid_jce_identity(d: &JceIdentity) -> bool {
    is_hex(&d.guid, 32)
        && is_uuid4_upper_or_lower(&d.tag20)
        && is_hex(&d.tag29, 36)
}

fn is_uuid4_upper_or_lower(s: &str) -> bool {
    // 8-4-4-4-12，第三段以 4 开头，第四段首字符为 8/9/a/b
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    let lens = [8usize, 4, 4, 4, 12];
    for (p, l) in parts.iter().zip(lens.iter()) {
        if p.len() != *l || !p.chars().all(|c| c.is_ascii_hexdigit()) {
            return false;
        }
    }
    parts[2].starts_with('4')
        && matches!(
            parts[3].chars().next().map(|c| c.to_ascii_lowercase()),
            Some('8' | '9' | 'a' | 'b')
        )
}

impl JceIdentity {
    /// 对齐 Python `init_jce_identity` 中的归一化：guid/tag29 小写、tag20 大写。
    pub fn normalized(mut self) -> Self {
        self.guid = self.guid.to_lowercase();
        self.tag29 = self.tag29.to_lowercase();
        self.tag20 = self.tag20.to_uppercase();
        self
    }
}

static IDENTITY: OnceLock<Mutex<JceIdentity>> = OnceLock::new();

fn identity_cell() -> &'static Mutex<JceIdentity> {
    IDENTITY.get_or_init(|| Mutex::new(default_jce_identity()))
}

pub fn get_jce_identity() -> JceIdentity {
    identity_cell().lock().clone()
}

/// 启动时调用：加载或生成身份并持久化。返回 (身份, 是否来自磁盘)。
pub fn init_jce_identity(data_dir: &std::path::Path) -> (JceIdentity, bool) {
    let state_path = data_dir.join("jce-state.json");
    let mut loaded: Option<JceIdentity> = None;
    let mut from_disk = false;
    if let Ok(raw) = std::fs::read_to_string(&state_path) {
        if let Ok(v) = serde_json::from_str::<JceIdentity>(&raw) {
            if is_valid_jce_identity(&v) {
                loaded = Some(v.normalized());
                from_disk = true;
            }
        }
    }
    let ident = match loaded {
        Some(v) => v,
        None => {
            let fresh = default_jce_identity();
            // 原子写：tmp + rename（对齐 Python tmp + os.replace + fsync）
            let tmp_path = state_path.with_extension(format!("tmp.{}", std::process::id()));
            let write = || -> std::io::Result<()> {
                use std::io::Write as _;
                if let Some(parent) = state_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let json = serde_json::to_string_pretty(&fresh)?;
                {
                    let mut f = std::fs::File::create(&tmp_path)?;
                    f.write_all(json.as_bytes())?;
                    f.write_all(b"\n")?;
                    f.sync_all()?;
                }
                std::fs::rename(&tmp_path, &state_path)?;
                Ok(())
            };
            if let Err(e) = write() {
                let _ = std::fs::remove_file(&tmp_path);
                log(
                    format!("[系统] JCE 身份持久化失败 ({e})，本次运行使用内存身份"),
                    0.0,
                );
            }
            fresh
        }
    };
    *identity_cell().lock() = ident.clone();
    (ident, from_disk)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_identity_is_valid() {
        for _ in 0..50 {
            let d = default_jce_identity();
            assert!(is_valid_jce_identity(&d), "{d:?}");
            assert_eq!(d.guid.len(), 32);
            assert_eq!(d.tag29.len(), 36);
            assert!(d.tag20.chars().all(|c| c == '-' || c.is_ascii_alphanumeric()));
        }
    }

    #[test]
    fn uuid4_validation() {
        assert!(is_uuid4_upper_or_lower("8B2A6D3E-1C4F-4A5B-9C6D-7E8F9A0B1C2D"));
        assert!(!is_uuid4_upper_or_lower("8B2A6D3E-1C4F-3A5B-9C6D-7E8F9A0B1C2D"));
        assert!(!is_uuid4_upper_or_lower("not-a-uuid"));
    }

    #[test]
    fn init_loads_from_disk_and_persists() {
        let dir = std::env::temp_dir().join(format!("yspl-jce-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (first, from_disk) = init_jce_identity(&dir);
        assert!(!from_disk);
        let raw = std::fs::read_to_string(dir.join("jce-state.json")).unwrap();
        assert!(raw.contains("\"guid\""));
        let (second, from_disk2) = init_jce_identity(&dir);
        assert!(from_disk2);
        assert_eq!(first.guid, second.guid);
        assert_eq!(first.tag20, second.tag20);
        assert_eq!(first.tag29, second.tag29);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_disk_state_regenerates() {
        let dir = std::env::temp_dir().join(format!("yspl-jce-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("jce-state.json"), "{\"guid\":\"zz\",\"tag20\":\"x\",\"tag29\":\"y\"}").unwrap();
        let (_, from_disk) = init_jce_identity(&dir);
        assert!(!from_disk);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
