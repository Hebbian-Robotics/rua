use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::task::AbortHandle;
use tokio::time::Instant;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hebbian_contracts::SequenceCameraHistory;

pub use hebbian_contracts::SequenceImageBoundary;

/// A historical JPEG with station retrieval timing, independent of robot state timing.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SequenceImage {
    pub camera: String,
    #[serde(serialize_with = "serialize_jpeg")]
    pub jpeg: Arc<[u8]>,
    pub retrieved_between_unix_seconds: [f64; 2],
    pub elapsed_seconds: f64,
    pub boundary: SequenceImageBoundary,
}

fn serialize_jpeg<S: serde::Serializer>(jpeg: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_bytes(jpeg)
}

/// Selected evidence from the latest model action sequence, bounded to eight images and 2 MiB.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SequenceImageHistory {
    pub call_id: String,
    pub images: Vec<SequenceImage>,
    pub missed_samples: usize,
    pub truncated: bool,
}

#[derive(Clone, Default)]
pub(crate) struct SequenceImages(Arc<Mutex<Option<LatestSequence>>>);

enum LatestSequence {
    Submitting(Arc<str>),
    Selected {
        selection: SequenceImageSelection,
        cached: Option<CachedImages>,
    },
}

struct ExecutionImageIdentity {
    execution_id: String,
    call_id: Arc<str>,
}

#[derive(Clone)]
pub(crate) struct SequenceImageSelection(Arc<ExecutionImageIdentity>);

impl SequenceImageSelection {
    pub(crate) fn execution_id(&self) -> &str {
        &self.0.execution_id
    }
}

pub(crate) struct SequenceImageSubmission {
    images: SequenceImages,
    call_id: Arc<str>,
}

impl SequenceImageSubmission {
    pub(crate) fn complete(self, execution_id: Option<&str>) -> Option<SequenceImageSelection> {
        self.images.finish_submission(&self.call_id, execution_id)
    }
}

impl Drop for SequenceImageSubmission {
    fn drop(&mut self) {
        self.images.finish_submission(&self.call_id, None);
    }
}

struct CachedImages {
    expires_at: Instant,
    history: SequenceImageHistory,
    expiry: AbortHandle,
}

impl Drop for CachedImages {
    fn drop(&mut self) {
        self.expiry.abort();
    }
}

impl SequenceImages {
    pub(crate) fn begin_submission(&self, call_id: &str) -> SequenceImageSubmission {
        let call_id = Arc::<str>::from(call_id);
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(LatestSequence::Submitting(Arc::clone(&call_id)));
        SequenceImageSubmission {
            images: self.clone(),
            call_id,
        }
    }

    fn finish_submission(
        &self,
        submission: &Arc<str>,
        execution_id: Option<&str>,
    ) -> Option<SequenceImageSelection> {
        let mut latest = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !matches!(latest.as_ref(), Some(LatestSequence::Submitting(current)) if Arc::ptr_eq(current, submission))
        {
            return None;
        }
        let selection = execution_id.map(|execution_id| {
            SequenceImageSelection(Arc::new(ExecutionImageIdentity {
                execution_id: execution_id.to_owned(),
                call_id: Arc::clone(submission),
            }))
        });
        *latest = selection.clone().map(|selection| LatestSequence::Selected {
            selection,
            cached: None,
        });
        selection
    }

    pub(crate) fn selection(&self) -> Option<SequenceImageSelection> {
        let latest = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match latest.as_ref()? {
            LatestSequence::Selected { selection, .. } => Some(selection.clone()),
            LatestSequence::Submitting(_) => None,
        }
    }

    pub(crate) fn cache(&self, selection: &SequenceImageSelection, history: SequenceCameraHistory) {
        let mut latest = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(LatestSequence::Selected {
            selection: current,
            cached,
        }) = latest.as_mut()
        else {
            return;
        };
        if !Arc::ptr_eq(&current.0, &selection.0) {
            return;
        }
        let images = history
            .images
            .into_iter()
            .map(|image| {
                Ok(SequenceImage {
                    camera: image.camera.to_string(),
                    jpeg: STANDARD.decode(image.frame.jpeg_base64)?.into(),
                    retrieved_between_unix_seconds: image.frame.retrieved_between_unix_seconds,
                    elapsed_seconds: image.elapsed_seconds,
                    boundary: image.boundary,
                })
            })
            .collect::<Result<Vec<_>, base64::DecodeError>>();
        if let Ok(images) = images {
            let expires_at = Instant::now()
                + Duration::from_secs_f64(history.expires_in_seconds.clamp(0.0, 300.0));
            let cache = Arc::downgrade(&self.0);
            let selection = Arc::downgrade(&selection.0);
            let expiry = tokio::spawn(async move {
                tokio::time::sleep_until(expires_at).await;
                if let Some(cache) = cache.upgrade() {
                    let mut cache = cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(LatestSequence::Selected {
                        selection: current,
                        cached,
                    }) = cache.as_mut()
                        && std::ptr::eq(selection.as_ptr(), Arc::as_ptr(&current.0))
                        && cached
                            .as_ref()
                            .is_some_and(|entry| entry.expires_at <= Instant::now())
                    {
                        *cached = None;
                    }
                }
            })
            .abort_handle();
            *cached = Some(CachedImages {
                expires_at,
                expiry,
                history: SequenceImageHistory {
                    call_id: current.0.call_id.to_string(),
                    images,
                    missed_samples: history.missed_samples,
                    truncated: history.truncated,
                },
            });
        }
    }

    pub(crate) fn snapshot(&self) -> Option<SequenceImageHistory> {
        let mut latest = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let LatestSequence::Selected { cached, .. } = latest.as_mut()? else {
            return None;
        };
        if cached
            .as_ref()
            .is_some_and(|entry| entry.expires_at <= Instant::now())
        {
            *cached = None;
        }
        cached.as_ref().map(|entry| entry.history.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hebbian_contracts::{ObservationFrame, SequenceCameraImage, SnapshotName};

    fn history(expires_in_seconds: f64, missed_samples: usize) -> SequenceCameraHistory {
        SequenceCameraHistory {
            expires_in_seconds,
            images: vec![SequenceCameraImage {
                camera: SnapshotName::try_from("front".to_owned()).unwrap(),
                frame: ObservationFrame {
                    jpeg_base64: "AQID".to_owned(),
                    captured_at_unix_ns: None,
                    retrieved_between_unix_seconds: [0.0, 1.0],
                },
                elapsed_seconds: 1.0,
                boundary: SequenceImageBoundary::End,
            }],
            missed_samples,
            truncated: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn delayed_submission_and_history_cannot_replace_the_latest_selection() {
        let images = SequenceImages::default();
        let previous = images
            .begin_submission("previous")
            .complete(Some("execution"))
            .unwrap();
        let older_submission = images.begin_submission("older");
        let latest = images
            .begin_submission("latest")
            .complete(Some("execution"))
            .unwrap();
        assert!(older_submission.complete(Some("late-reply")).is_none());

        images.cache(&previous, history(10.0, 1));
        assert!(images.snapshot().is_none());
        images.cache(&latest, history(10.0, 2));
        let snapshot = images.snapshot().unwrap();
        assert_eq!(snapshot.call_id, "latest");
        assert_eq!(snapshot.missed_samples, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_history_releases_jpeg_at_its_deadline() {
        let images = SequenceImages::default();
        let selection = images
            .begin_submission("call")
            .complete(Some("execution"))
            .unwrap();
        images.cache(&selection, history(2.0, 0));
        let jpeg = Arc::downgrade(&images.snapshot().unwrap().images[0].jpeg);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(jpeg.upgrade().is_some());
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(jpeg.upgrade().is_none());
    }
}
