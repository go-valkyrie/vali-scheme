//! The loaders every host writes (ADR 0028 #3): libraries held in memory,
//! libraries searched for in directories, and several loaders asked in
//! turn.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use blocking::unblock;

use crate::library::{LibraryName, NamePart};
use crate::loader::{AnyLoader, Identity, LoadError, Loader, Source};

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
    async fn load(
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
/// `..` resolved first (ADR 0009 #8 and #12). It reads files on a pool of
/// threads, not the one that awaits it.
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

    /// The path of the file that would hold `name`, below any root.
    fn relative(name: &LibraryName) -> Option<String> {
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
        Some(relative)
    }
}

impl Loader for Directory {
    async fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        let Some(relative) = Directory::relative(name) else {
            return Ok(None);
        };
        let identity = Identity::new(&relative);
        let roots = self.roots.clone();
        let Some((text, resolved)) = unblock(move || read_library(&roots, &relative)).await? else {
            return Ok(None);
        };
        if let Some(resolved) = resolved {
            self.served().insert(identity.clone(), resolved);
        }
        Ok(Some(Source::scheme(identity, text)))
    }

    async fn include(&self, path: &str, from: &Identity) -> Result<Option<String>, LoadError> {
        let Some((file, root)) = self.served().get(from).cloned() else {
            return Ok(None);
        };
        let path = path.to_owned();
        unblock(move || read_include(&path, &file, &root)).await
    }
}

/// The text of the library at `relative` below the first root that has it,
/// and its file and root, resolved, if they can be.
#[allow(clippy::type_complexity)]
fn read_library(
    roots: &[PathBuf],
    relative: &str,
) -> Result<Option<(String, Option<(PathBuf, PathBuf)>)>, LoadError> {
    let found = roots
        .iter()
        .map(|root| (root.join(relative), root))
        .find(|(file, _)| file.is_file());
    let Some((file, root)) = found else {
        return Ok(None);
    };
    let text = read(&file)?;
    let resolved = file.canonicalize().ok().zip(root.canonicalize().ok());
    Ok(Some((text, resolved)))
}

/// The text of the file `path`, which `file` includes, if it is below
/// `root`.
fn read_include(path: &str, file: &Path, root: &Path) -> Result<Option<String>, LoadError> {
    let Some(dir) = file.parent() else {
        return Ok(None);
    };
    let Ok(resolved) = dir.join(path).canonicalize() else {
        return Ok(None);
    };
    if !resolved.starts_with(root) {
        return Ok(None);
    }
    read(&resolved).map(Some)
}

fn read(file: &Path) -> Result<String, LoadError> {
    std::fs::read_to_string(file).map_err(|e| LoadError {
        message: format!("{}: {e}", file.display()),
    })
}

/// Loaders asked in turn: the first that has a library serves it, and an
/// include is read by the first that allows it.
#[derive(Clone, Default)]
pub struct Chain {
    loaders: Vec<Arc<dyn AnyLoader>>,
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

    /// Asks `loader` too, after the loaders already given: an `Arc` of one,
    /// if the host keeps a share of it.
    pub fn with(mut self, loader: impl Loader + Send + Sync + 'static) -> Chain {
        self.loaders.push(Arc::new(loader));
        self
    }
}

impl Loader for Chain {
    async fn load(
        &self,
        name: &LibraryName,
        importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        for loader in &self.loaders {
            if let Some(source) = Arc::clone(loader)
                .load_owned(name.clone(), importer.cloned())
                .await?
            {
                return Ok(Some(source));
            }
        }
        Ok(None)
    }

    async fn include(&self, path: &str, from: &Identity) -> Result<Option<String>, LoadError> {
        for loader in &self.loaders {
            if let Some(text) = Arc::clone(loader)
                .include_owned(path.to_owned(), from.clone())
                .await?
            {
                return Ok(Some(text));
            }
        }
        Ok(None)
    }
}
