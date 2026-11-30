use std::path::{Component, Path, PathBuf};

/// Persistent key/value storage compatible with LEAN's algorithm-facing
/// ObjectStore surface. Container runs mount the host store at
/// `/data/object-store`, so backtests and live deployments on one node share
/// model artifacts across container replacement and restarts.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "python", pyo3::pyclass(name = "ObjectStore"))]
pub struct ObjectStoreHandle {
    root: PathBuf,
}

impl ObjectStoreHandle {
    pub fn from_environment() -> Self {
        let root = std::env::var_os("RLEAN_OBJECT_STORE_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .map(|home| home.join(".rlean").join("object-store"))
            })
            .unwrap_or_else(|| PathBuf::from(".rlean-object-store"));
        Self { root }
    }

    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn path_for_key(&self, key: &str) -> Result<PathBuf, String> {
        let key = key.trim();
        if key.is_empty() {
            return Err("ObjectStore key cannot be empty".to_string());
        }
        // QuantConnect names organization Object Store keys from a logical
        // `/` root. Strip that marker before resolving against rlean's host
        // store; it must never become a filesystem-absolute path.
        let logical = key.trim_start_matches('/');
        if logical.is_empty() {
            return Err("ObjectStore key cannot be the store root".to_string());
        }
        let relative = Path::new(logical);
        if relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(format!("invalid ObjectStore key '{key}'"));
        }
        Ok(self.root.join(relative))
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.path_for_key(key).is_ok_and(|path| path.is_file())
    }

    pub fn save_bytes(&self, key: &str, value: &[u8]) -> Result<bool, String> {
        let path = self.path_for_key(key)?;
        let parent = path
            .parent()
            .ok_or_else(|| "ObjectStore key has no parent".to_string())?;
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("create ObjectStore directory: {error}"))?;
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| "ObjectStore key is not valid UTF-8".to_string())?;
        let temporary = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
        std::fs::write(&temporary, value)
            .map_err(|error| format!("write ObjectStore temporary file: {error}"))?;
        std::fs::rename(&temporary, &path)
            .map_err(|error| format!("publish ObjectStore value: {error}"))?;
        Ok(true)
    }

    pub fn save(&self, key: &str, value: &str) -> Result<bool, String> {
        self.save_bytes(key, value.as_bytes())
    }

    pub fn read_bytes(&self, key: &str) -> Result<Vec<u8>, String> {
        let path = self.path_for_key(key)?;
        std::fs::read(path).map_err(|error| format!("read ObjectStore key '{key}': {error}"))
    }

    pub fn read(&self, key: &str) -> Result<String, String> {
        String::from_utf8(self.read_bytes(key)?)
            .map_err(|error| format!("ObjectStore key '{key}' is not UTF-8: {error}"))
    }

    pub fn delete(&self, key: &str) -> Result<bool, String> {
        let path = self.path_for_key(key)?;
        if !path.exists() {
            return Ok(false);
        }
        std::fs::remove_file(path)
            .map_err(|error| format!("delete ObjectStore key '{key}': {error}"))?;
        Ok(true)
    }

    pub fn get_file_path(&self, key: &str) -> Result<String, String> {
        Ok(self.path_for_key(key)?.to_string_lossy().into_owned())
    }
}

#[cfg(feature = "python")]
#[pyo3::pymethods]
impl ObjectStoreHandle {
    #[pyo3(name = "contains_key")]
    fn py_contains_key(&self, key: &str) -> bool {
        self.contains_key(key)
    }

    #[pyo3(name = "save")]
    fn py_save(&self, key: &str, value: &str) -> pyo3::PyResult<bool> {
        self.save(key, value)
            .map_err(pyo3::exceptions::PyIOError::new_err)
    }

    #[pyo3(name = "read")]
    fn py_read(&self, key: &str) -> pyo3::PyResult<String> {
        self.read(key).map_err(pyo3::exceptions::PyIOError::new_err)
    }

    #[pyo3(name = "delete")]
    fn py_delete(&self, key: &str) -> pyo3::PyResult<bool> {
        self.delete(key)
            .map_err(pyo3::exceptions::PyIOError::new_err)
    }

    #[pyo3(name = "get_file_path")]
    fn py_get_file_path(&self, key: &str) -> pyo3::PyResult<String> {
        self.get_file_path(key)
            .map_err(pyo3::exceptions::PyValueError::new_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_persist_across_store_instances_and_reject_escape_keys() {
        let root =
            std::env::temp_dir().join(format!("rlean-object-store-test-{}", std::process::id()));
        let first = ObjectStoreHandle::new(&root);
        assert!(first
            .save("models/har-v1.json", "{\"ready\":true}")
            .unwrap());

        let second = ObjectStoreHandle::new(&root);
        assert!(second.contains_key("models/har-v1.json"));
        assert_eq!(
            second.read("models/har-v1.json").unwrap(),
            "{\"ready\":true}"
        );
        assert_eq!(
            second.read("/models/har-v1.json").unwrap(),
            "{\"ready\":true}"
        );
        assert!(second.save("../escape", "no").is_err());
        assert!(second.save("/../escape", "no").is_err());
        assert!(second.delete("models/har-v1.json").unwrap());
        assert!(!second.contains_key("models/har-v1.json"));
        let _ = std::fs::remove_dir_all(root);
    }
}
