use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use libloading::Library;

use super::error::{FbResult, FirebirdError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FbMajorVersion {
    V25,
    V30,
    V40,
    V50,
}

#[derive(Debug, Clone)]
pub struct FbClientBundle {
    pub version: FbMajorVersion,
    /// Root folder containing fbclient + firebird.msg + plugins/ + intl/
    pub root: PathBuf,
    /// Full path to fbclient library file.
    pub fbclient: PathBuf,
}

impl FbClientBundle {
    pub fn validate(&self) -> FbResult<()> {
        if !self.fbclient.is_file() {
            return Err(FirebirdError::client_load(format!(
                "fbclient not found: {}",
                self.fbclient.display()
            )));
        }
        // Plugins are required for FB3+ (Srp/WireCrypt/engine). Warn by returning error only when missing root.
        if !self.root.is_dir() {
            return Err(FirebirdError::client_load(format!(
                "Firebird bundle root not found: {}",
                self.root.display()
            )));
        }
        Ok(())
    }

    /// Environment variables commonly needed for portable FB3+ bundles.
    ///
    /// # Safety
    /// Process-global env mutation is not thread-safe. Call during single-threaded startup
    /// before loading multiple fbclient versions, or prefer per-version helper process.
    pub unsafe fn apply_portable_env(&self) {
        // Process-global: when using multiple versions in one process, prefer helper-process isolation.
        unsafe {
            std::env::set_var("FIREBIRD", &self.root);
            std::env::set_var("FIREBIRD_LOCK", self.root.join("lock"));
            std::env::set_var("FIREBIRD_MSG", self.root.join("firebird.msg"));
        }
    }
}

/// Dynamically loaded fbclient. Keeps the library alive.
pub struct LoadedFbClient {
    pub version: FbMajorVersion,
    pub path: PathBuf,
    _lib: Library,
}

impl LoadedFbClient {
    pub fn library(&self) -> &Library {
        &self._lib
    }

    /// Resolve a symbol by name.
    ///
    /// # Safety
    /// Caller must cast to the correct function signature.
    pub unsafe fn symbol<T>(&self, name: &[u8]) -> FbResult<libloading::Symbol<'_, T>> {
        unsafe { self._lib.get(name) }.map_err(|e| {
            FirebirdError::client_load(format!(
                "symbol {} not found in {}: {e}",
                String::from_utf8_lossy(name),
                self.path.display()
            ))
        })
    }
}

pub struct FbClientRegistry {
    inner: Mutex<HashMap<PathBuf, Arc<LoadedFbClient>>>,
}

impl Default for FbClientRegistry {
    fn default() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }
}

impl FbClientRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load(&self, bundle: &FbClientBundle) -> FbResult<Arc<LoadedFbClient>> {
        bundle.validate()?;
        let key = bundle
            .fbclient
            .canonicalize()
            .unwrap_or_else(|_| bundle.fbclient.clone());
        if let Some(existing) = self.inner.lock().unwrap().get(&key).cloned() {
            return Ok(existing);
        }

        // SAFETY: caller is responsible for process-global env mutation timing.
        unsafe { bundle.apply_portable_env() };
        let lib = unsafe { load_library_local(&bundle.fbclient)? };
        let loaded = Arc::new(LoadedFbClient {
            version: bundle.version,
            path: bundle.fbclient.clone(),
            _lib: lib,
        });
        self.inner.lock().unwrap().insert(key, loaded.clone());
        Ok(loaded)
    }
}

#[cfg(unix)]
unsafe fn load_library_local(path: &Path) -> FbResult<Library> {
    use libloading::os::unix::{Library as UnixLib, RTLD_LOCAL, RTLD_NOW};
    unsafe { UnixLib::open(Some(path), RTLD_LOCAL | RTLD_NOW) }
        .map(Into::into)
        .map_err(|e| FirebirdError::client_load(format!("dlopen {} failed: {e}", path.display())))
}

#[cfg(windows)]
unsafe fn load_library_local(path: &Path) -> FbResult<Library> {
    // Full path avoids loading a system fbclient.dll by accident.
    unsafe { Library::new(path) }.map_err(|e| {
        FirebirdError::client_load(format!("LoadLibrary {} failed: {e}", path.display()))
    })
}
