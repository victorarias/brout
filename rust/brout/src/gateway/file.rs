use std::fs;
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::config::{Config, Host, parse_toml};
use super::toml;
use super::{Error, Store};
use crate::BoxFuture;
use crate::golang::{path_error, quote};

/// The store brout serve uses: the config.toml at path. load reads the document
/// from it and refuses true in place of a secret, because a file must hold the
/// value. save rewrites the file with the document and the host fields the file
/// already has, listen and [log], through a temporary file and a rename, with
/// mode 600. save drops the file's comments. When path is a symbolic link, save
/// writes the file it points to.
///
/// Both do their file work on tokio's blocking threads. A save whose future is
/// dropped still runs to its end.
pub fn file(path: impl Into<PathBuf>) -> Arc<dyn Store> {
    Arc::new(FileStore { path: path.into() })
}

struct FileStore {
    path: PathBuf,
}

impl Store for FileStore {
    fn load(&self) -> BoxFuture<'_, Result<Config, Error>> {
        let path = self.path.clone();
        Box::pin(blocking(move || load(&path)))
    }

    fn save(&self, doc: Config) -> BoxFuture<'_, Result<(), Error>> {
        let path = self.path.clone();
        Box::pin(blocking(move || save(&path, &doc)))
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, Error> + Send + 'static) -> Result<T, Error> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(err) => Err(Error::from(format!("the file work stopped: {err}"))),
    }
}

/// Reads the document of the config.toml at path, as [`file`]'s store does.
fn load(path: &Path) -> Result<Config, Error> {
    let data = fs::read(path).map_err(|err| path_error("open", path, &err))?;
    let (doc, _) = parse_toml(&data)?;
    let kept = |source: String| {
        let message = format!("{source} is true, which keeps a stored secret; a config file must hold the secret itself");
        Err(Error::field(&source, message))
    };
    for (name, p) in &doc.providers {
        if p.api_key.is_kept() {
            return kept(format!("providers.{name}.api_key"));
        }
        if let Some((h, _)) = p.headers.iter().find(|(_, v)| v.is_kept()) {
            return kept(format!("providers.{name}.headers.{}", quote(h)));
        }
    }
    Ok(doc)
}

fn save(path: &Path, doc: &Config) -> Result<(), Error> {
    let (head, tail) = host_fields(path)?;
    let mut text = String::new();
    if !head.is_empty() {
        text.push_str(&head);
        text.push('\n');
    }
    text.push_str(&doc.toml());
    if !tail.is_empty() {
        text.push('\n');
        text.push_str(&tail);
    }

    // Keep a link, such as one into a dotfiles repository.
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let (temporary, mut out) = create_beside(&path)?;
    let written = out.write_all(text.as_bytes()).map_err(|err| path_error("write", &temporary, &err));
    let written = written.and_then(|()| out.sync_all().map_err(|err| path_error("sync", &temporary, &err)));
    let moved = written.and_then(|()| {
        fs::rename(&temporary, &path).map_err(|err| format!("rename {} {}: {}", temporary.display(), path.display(), crate::golang::os_error(&err)))
    });
    moved.map_err(|err| {
        let _ = fs::remove_file(&temporary); // the first error is the one to report
        Error::from(err)
    })
}

/// Creates a file next to path that only this user can read.
fn create_beside(path: &Path) -> Result<(PathBuf, fs::File), Error> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    loop {
        let mut random = [0; 4];
        getrandom::fill(&mut random).map_err(|err| Error::from(err.to_string()))?;
        let temporary = path.with_file_name(format!(".{name}.{}", u32::from_ne_bytes(random)));
        match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary) {
            Ok(file) => return Ok((temporary, file)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(path_error("open", &temporary, &err).into()),
        }
    }
}

/// The file's listen and [log] as TOML: the first goes before the document and
/// the second after it. A missing file has none.
fn host_fields(path: &Path) -> Result<(String, String), Error> {
    let data = match fs::read(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        read => read.map_err(|err| path_error("open", path, &err))?,
    };
    let host = Host::parse(&data)?;
    let head = host.listen.map(|listen| format!("listen = {}\n", toml::string(&listen)));
    let tail = host.log.map(|log| {
        let enabled = log.enabled.map(|enabled| format!("enabled = {enabled}\n"));
        let dir = log.dir.map(|dir| format!("dir = {}\n", toml::string(&dir)));
        format!("[log]\n{}{}", enabled.unwrap_or_default(), dir.unwrap_or_default())
    });
    Ok((head.unwrap_or_default(), tail.unwrap_or_default()))
}
