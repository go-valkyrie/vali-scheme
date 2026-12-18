//! The loaders every host writes (ADR 0028 #3): libraries held in memory,
//! libraries searched for in directories, and several loaders asked in
//! turn.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::library::{LibraryName, NamePart};
use crate::loader::{Identity, LoadError, Loader, Source};

/// Libraries held in memory, by name: Scheme text, or native libraries.
/// Each library's identity is its name, as `(app main)` writes it, with
/// `native:` before it for a native library. It serves no includes.
///
/// ```
/// use vali_compiler::Libraries;
/// use vali_runtime::NativeLibrary;
///
/// let libraries = Libraries::new()
///     .scheme("(app main)", "(define-library (app main) (import (host)))")
///     .native(NativeLibrary::new(&["host"]));
/// ```
#[derive(Clone, Debug, Default)]
pub struct Libraries {
    libraries: HashMap<LibraryName, Source>,
}

impl Libraries {
    /// No libraries.
    pub fn new() -> Libraries {
        Libraries::default()
    }

    /// Adds the library `name`, written `(app main)`, whose source is
    /// `text`, a `define-library` form naming it.
    ///
    /// # Panics
    ///
    /// If `name` is not a library name.
    #[track_caller]
    pub fn scheme(mut self, name: &str, text: impl Into<String>) -> Libraries {
        let parsed =
            LibraryName::parse(name).unwrap_or_else(|| panic!("{name:?} is not a library name"));
        let identity = Identity::new(&parsed.to_string());
        self.libraries
            .insert(parsed, Source::scheme(identity, text));
        self
    }

    /// Adds `library`, under the name it was made with.
    pub fn native(mut self, library: impl Into<Arc<vali_runtime::NativeLibrary>>) -> Libraries {
        let library = library.into();
        let name = LibraryName::new(library.name().iter().map(String::as_str));
        let identity = Identity::new(&format!("native:{name}"));
        self.libraries
            .insert(name, Source::native(identity, library));
        self
    }
}

impl Loader for Libraries {
    fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        Ok(self.libraries.get(name).cloned())
    }
}

/// Libraries in files under one or more roots: `(app main)` is
/// `app/main.sld` under the first root that has it. A library's identity
/// is that path, never the machine's (ADR 0009 #2 and #11). What a library
/// includes is read beside it, and only from below its root, links and
/// `..` resolved first (ADR 0009 #8 and #12).
#[derive(Debug, Default)]
pub struct Directory {
    roots: Vec<PathBuf>,
    /// For each library or program served from a file: the file, and the
    /// root its includes may read below.
    served: Mutex<HashMap<Identity, (PathBuf, PathBuf)>>,
}

impl Directory {
    /// Libraries under `root`.
    pub fn new(root: impl Into<PathBuf>) -> Directory {
        Directory::default().root(root)
    }

    /// Libraries under the roots in `roots`, searched in order.
    pub fn search(roots: impl IntoIterator<Item = PathBuf>) -> Directory {
        Directory {
            roots: roots.into_iter().collect(),
            ..Directory::default()
        }
    }

    /// Searches `root` too, after the roots already given.
    pub fn root(mut self, root: impl Into<PathBuf>) -> Directory {
        self.roots.push(root.into());
        self
    }

    /// Records that the program `identity` is the file `file`, so what it
    /// includes is read from beside it, and from nowhere above.
    pub fn serve_program(&self, identity: &Identity, file: &Path) {
        let dir = file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if let (Ok(file), Ok(dir)) = (file.canonicalize(), dir.canonicalize()) {
            self.served().insert(identity.clone(), (file, dir));
        }
    }

    fn served(&self) -> std::sync::MutexGuard<'_, HashMap<Identity, (PathBuf, PathBuf)>> {
        self.served.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The file `name` is, relative to a root, if there is one: its path
    /// under the root, the file, and the root.
    fn find(&self, name: &LibraryName) -> Option<(String, PathBuf, PathBuf)> {
        let mut relative = String::new();
        for part in &name.0 {
            let part = match part {
                NamePart::Symbol(s) => s.clone(),
                NamePart::Number(n) => n.to_string(),
            };
            // A name is not a way out of the root.
            if part.is_empty() || part == "." || part == ".." || part.contains(['/', '\\', '\0']) {
                return None;
            }
            if !relative.is_empty() {
                relative.push('/');
            }
            relative.push_str(&part);
        }
        relative.push_str(".sld");
        self.roots.iter().find_map(|root| {
            let file = root.join(&relative);
            file.is_file()
                .then(|| (relative.clone(), file, root.clone()))
        })
    }
}

impl Loader for Directory {
    fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        let Some((relative, file, root)) = self.find(name) else {
            return Ok(None);
        };
        let text = std::fs::read_to_string(&file).map_err(|e| LoadError {
            message: format!("{}: {e}", file.display()),
        })?;
        let identity = Identity::new(&relative);
        if let (Ok(file), Ok(root)) = (file.canonicalize(), root.canonicalize()) {
            self.served().insert(identity.clone(), (file, root));
        }
        Ok(Some(Source::scheme(identity, text)))
    }

    fn include(&self, path: &str, from: &Identity) -> Result<Option<String>, LoadError> {
        let Some((file, root)) = self.served().get(from).cloned() else {
            return Ok(None);
        };
        let Some(dir) = file.parent() else {
            return Ok(None);
        };
        let Ok(resolved) = dir.join(path).canonicalize() else {
            return Ok(None);
        };
        if !resolved.starts_with(&root) {
            return Ok(None);
        }
        std::fs::read_to_string(&resolved)
            .map(Some)
            .map_err(|e| LoadError {
                message: format!("{}: {e}", resolved.display()),
            })
    }
}

/// Loaders asked in turn: the first that has a library serves it, and an
/// include is read by the first that allows it.
#[derive(Clone, Default)]
pub struct Chain {
    loaders: Vec<Arc<dyn Loader + Send + Sync>>,
}

impl std::fmt::Debug for Chain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Chain")
            .field("loaders", &self.loaders.len())
            .finish()
    }
}

impl Chain {
    /// No loaders.
    pub fn new() -> Chain {
        Chain::default()
    }

    /// Asks `loader` too, after the loaders already given.
    pub fn with(mut self, loader: impl Loader + Send + Sync + 'static) -> Chain {
        self.loaders.push(Arc::new(loader));
        self
    }

    /// As [`Chain::with`], for a loader already shared.
    pub fn with_shared(mut self, loader: Arc<dyn Loader + Send + Sync>) -> Chain {
        self.loaders.push(loader);
        self
    }
}

impl Loader for Chain {
    fn load(
        &self,
        name: &LibraryName,
        importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        for loader in &self.loaders {
            if let Some(source) = loader.load(name, importer)? {
                return Ok(Some(source));
            }
        }
        Ok(None)
    }

    fn include(&self, path: &str, from: &Identity) -> Result<Option<String>, LoadError> {
        for loader in &self.loaders {
            if let Some(text) = loader.include(path, from)? {
                return Ok(Some(text));
            }
        }
        Ok(None)
    }
}
