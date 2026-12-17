use crate::{Error, Recording, RecordingArchive, Recordings};
use std::{
    fs,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveStatus {
    Ok,
    Unavailable,
    NotConfigured,
}

type ArchiveUploadGuard = dyn Fn(&str) -> bool + Send + Sync;

#[derive(Clone)]
pub struct RecordingLibrary {
    pub(crate) directory: PathBuf,
    pub(crate) archive: Option<RecordingArchive>,
    active_recording: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    archive_upload_pending: Arc<ArchiveUploadGuard>,
}
impl RecordingLibrary {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
            archive: None,
            active_recording: Arc::new(|| None),
            archive_upload_pending: Arc::new(|_| false),
        }
    }
    #[must_use]
    pub fn with_active_recording(
        mut self,
        active_recording: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.active_recording = Arc::new(active_recording);
        self
    }
    #[must_use]
    pub fn with_archive_upload_guard(
        mut self,
        upload_pending: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.archive_upload_pending = Arc::new(upload_pending);
        self
    }
    #[must_use]
    pub fn with_archive(mut self, archive: Option<RecordingArchive>) -> Self {
        self.archive = archive;
        self
    }
    pub(crate) fn active_recording(&self) -> Option<String> {
        (self.active_recording)()
    }
    pub fn recordings(&self) -> Result<Recordings, Error> {
        let active = self.active_recording();
        let mut recordings = Vec::new();
        if !self.directory.is_dir() {
            return Ok(Recordings { active, recordings });
        }
        for directory in visible_entries(&self.directory)? {
            if !directory.is_dir() {
                continue;
            }
            let Some(name) = directory.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let mcap_path = format!("{name}/recording.mcap");
            let size_bytes = self
                .safe_file(&mcap_path)
                .ok()
                .and_then(|path| path.metadata().ok())
                .map(|metadata| metadata.len());
            // INVARIANT: An unrelated directory must never become a deletable recording.
            // The active recorder may not have created its archive yet.
            if size_bytes.is_none() && active.as_deref() != Some(name) {
                continue;
            }
            recordings.push(Recording {
                name: name.to_owned(),
                mcap_path: size_bytes.map(|_| mcap_path),
                size_bytes: size_bytes.unwrap_or(0),
            });
        }
        recordings.sort_by(|left, right| right.name.cmp(&left.name));
        Ok(Recordings { active, recordings })
    }
    pub async fn with_archived(&self) -> Result<(Recordings, ArchiveStatus), Error> {
        let library = self.clone();
        let mut listed = tokio::task::spawn_blocking(move || library.recordings()).await??;
        let Some(archive) = &self.archive else {
            return Ok((listed, ArchiveStatus::NotConfigured));
        };
        let remote = match archive.recordings().await {
            Ok(recordings) => recordings,
            Err(error) => {
                tracing::warn!(%error, "Cannot list archived recordings");
                return Ok((listed, ArchiveStatus::Unavailable));
            }
        };
        let mut by_name: std::collections::BTreeMap<_, _> = listed
            .recordings
            .into_iter()
            .map(|recording| (recording.name.clone(), recording))
            .collect();
        for recording in remote {
            if listed.active.as_deref() != Some(recording.name.as_str()) {
                by_name.insert(recording.name.clone(), recording);
            }
        }
        listed.recordings = by_name.into_values().rev().collect();
        Ok((listed, ArchiveStatus::Ok))
    }
    pub async fn contains(&self, name: &str) -> Result<bool, Error> {
        let library = self.clone();
        let path = format!("{name}/recording.mcap");
        match tokio::task::spawn_blocking(move || library.recording_file(&path)).await? {
            Ok(_) => return Ok(true),
            Err(Error::NotFound) => {}
            Err(error) => return Err(error),
        }
        let Some(archive) = &self.archive else {
            return Ok(false);
        };
        let metadata_only = object_store::GetOptions {
            head: true,
            ..object_store::GetOptions::default()
        };
        match archive.get(name, metadata_only).await {
            Ok(_) => Ok(true),
            Err(Error::NotFound) => Ok(false),
            Err(error) => Err(error),
        }
    }
    pub fn delete_recording(&self, name: &str) -> Result<(), Error> {
        if self.active_recording().as_deref() == Some(name) {
            return Err(Error::RecordingInProgress);
        }
        if (self.archive_upload_pending)(name) {
            return Err(Error::ArchiveUploadInProgress);
        }
        // INVARIANT: Resolve only the exact directory name returned by the listing.
        let recording = self.listed(name)?;
        fs::remove_dir_all(self.directory.join(&recording.name))?;
        Ok(())
    }
    pub(crate) fn listed(&self, name: &str) -> Result<Recording, Error> {
        self.recordings()?
            .recordings
            .into_iter()
            .find(|recording| recording.name == name)
            .ok_or(Error::NotFound)
    }
    // INVARIANT: Only visible recording files resolve; symlinks and traversal are refused.
    pub fn recording_file(&self, relative: &str) -> Result<PathBuf, Error> {
        self.safe_file(relative)
    }
    pub(crate) fn safe_file(&self, relative: &str) -> Result<PathBuf, Error> {
        let path = Path::new(relative);
        let has_only_visible_components = path.components().all(|component| {
            matches!(component, Component::Normal(part) if !part.to_string_lossy().starts_with('.'))
        });
        let is_mcap_file = path
            .extension()
            .is_some_and(|extension| extension == "mcap");
        if !has_only_visible_components || !is_mcap_file {
            return Err(Error::NotFound);
        }
        let root = self.directory.canonicalize().map_err(|_| Error::NotFound)?;
        let mut resolved = root.clone();
        for component in path.components() {
            resolved.push(component);
            if fs::symlink_metadata(&resolved)
                .map_err(|_| Error::NotFound)?
                .file_type()
                .is_symlink()
            {
                return Err(Error::NotFound);
            }
        }
        if !resolved.is_file() || !resolved.starts_with(root) {
            return Err(Error::NotFound);
        }
        Ok(resolved)
    }
}
fn visible_entries(directory: &Path) -> Result<Vec<PathBuf>, Error> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with('.') && !entry.file_type()?.is_symlink()
        {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}
