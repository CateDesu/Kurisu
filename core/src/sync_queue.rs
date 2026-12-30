use anyhow::Result;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

use crate::{anilist, commands::AppState, db::Db, models::ListEntry};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Patch {
    pub status: Option<String>,
    pub progress: Option<i64>,
    pub score: Option<f64>,
    pub repeat: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playback: Option<PlaybackProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automatic_completion: Option<AutomaticCompletion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_completion: Option<ExplicitCompletion>,
    // A score or retry error can supersede the message that flagged an older completion.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) legacy_completion_review: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_baseline: Option<CompletionBaseline>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) review_status: Option<ReviewStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) review_target: Option<ReviewTarget>,
}

// A reviewed absence authorizes creation. A missing target predates this review.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct ReviewTarget {
    entry_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ReviewStatus {
    total: Option<i64>,
    status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CompletionBaseline {
    id: i64,
    updated_at: Option<i64>,
    status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    progress: Option<i64>,
    repeat: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ExplicitCompletion {
    progress: Option<i64>,
    repeat: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prior_repeat: Option<i64>,
    // Older completions can contain an inferred rewatch count alongside a newly entered episode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_repeat: Option<i64>,
    rewatch: Option<(i64, i64)>,
}

impl ExplicitCompletion {
    pub(crate) fn new(
        progress: Option<i64>,
        repeat: Option<i64>,
        before: Option<&ListEntry>,
    ) -> Self {
        Self {
            progress: progress.map(|progress| progress.max(0)),
            repeat,
            prior_repeat: None,
            legacy_repeat: None,
            rewatch: before
                .filter(|entry| entry.status == "REPEATING")
                .map(|entry| (entry.progress, entry.repeat)),
        }
    }

    pub(crate) fn values(&self, total: Option<i64>) -> (Option<i64>, Option<i64>) {
        let repeat = if total
            .zip(self.rewatch)
            .is_some_and(|(total, (progress, _))| progress < total)
        {
            self.projected_repeat()
        } else {
            self.repeat
                .or(self.prior_repeat)
                .or(self.legacy_repeat.filter(|_| total.is_some()))
        };
        (total.or(self.progress), repeat)
    }

    fn projected_repeat(&self) -> Option<i64> {
        self.repeat
            .or_else(|| {
                self.rewatch
                    .map(|(_, repeat)| repeat.saturating_add(1).min(1000))
            })
            .or(self.prior_repeat)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct AutomaticCompletion {
    // The fields to keep when the requested episode is no longer the finale.
    status: Option<String>,
    repeat: Option<i64>,
}

impl AutomaticCompletion {
    pub(crate) fn new(repeat: Option<i64>) -> Self {
        Self {
            status: None,
            repeat,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct PlaybackProgress {
    episode: i64,
    prior_status: Option<String>,
    prior_progress: Option<i64>,
    prior_repeat: Option<i64>,
    manual_status: bool,
    manual_repeat: bool,
}

impl Patch {
    fn apply_completion_total(&mut self, total: Option<i64>) {
        if let Some(completion) = &self.automatic_completion {
            if total != self.progress {
                self.status.clone_from(&completion.status);
                self.repeat = completion.repeat;
            }
        }
    }

    fn merge(&mut self, newer: &Self) {
        if newer.status.is_some() {
            self.status.clone_from(&newer.status);
        }
        if newer.progress.is_some() {
            self.progress = newer.progress;
        }
        if newer.score.is_some() {
            self.score = newer.score;
        }
        if newer.repeat.is_some() {
            self.repeat = newer.repeat;
        }
    }

    // Older queues stored decrements without the corresponding status change.
    fn reopen_completed(&mut self, total: Option<i64>, before: Option<&ListEntry>) {
        if self.status.is_none()
            && self
                .progress
                .is_some_and(|progress| crate::commands::reopens_completed(before, total, progress))
        {
            self.status = Some("CURRENT".into());
        }
    }

    pub fn apply(&self, entry: &mut ListEntry) {
        if let Some(status) = &self.status {
            entry.status.clone_from(status);
        }
        if let Some(progress) = self.progress {
            entry.progress = progress;
        }
        if let Some(score) = self.score {
            entry.score = Some(score);
        }
        if let Some(repeat) = self.repeat {
            entry.repeat = repeat;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Pending {
    pub media_id: i64,
    #[serde(default)]
    pub deleting: bool,
    // A resolved removal target can differ from the saved edit baseline.
    #[serde(default)]
    pub deletion_id: Option<i64>,
    pub base: Option<ListEntry>,
    pub patch: Patch,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_error: Option<String>,
    pub conflict: bool,
    #[serde(default)]
    pub missing_media: bool,
    #[serde(default)]
    pub score_format: Option<String>,
    // Older rows use the patch progress and the remote baseline.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub playback: bool,
    // Re-entry changes the intent's scale, never the offline baseline's scale.
    #[serde(default)]
    pub base_score_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejected_progress: Option<anilist::IncompatibleEntryWrite>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejected_total: Option<i64>,
}

const PROGRESS_EXCEEDS_TOTAL: &str =
    "The saved progress exceeds AniList's episode total. Edit the progress before syncing.";
const FORCED_COMPLETION: &str =
    "AniList marked this entry Completed. Lower the saved progress before sending again.";
const ENTRY_REPLACED: &str =
    "AniList replaced this entry while a change was waiting. Choose which version to keep.";
pub(crate) const REMOVAL_PENDING: &str =
    "Removal is pending. Retry it or keep the AniList version before editing.";
pub(crate) const REMOVAL_REVIEW: &str =
    "Removal is pending. Send saved change retries removal. Keep AniList version cancels it.";
const LEGACY_COMPLETION_UNKNOWN: &str =
    "AniList has no episode total. Review this older completion before syncing. The saved episode and rewatch values may have been filled in automatically.";

impl Pending {
    pub(crate) fn needs_cleanup_only(&self) -> bool {
        !self.deleting
            && !self.missing_media
            && !self.conflict
            && self.base.as_ref().is_some_and(|base| base.id.is_some())
            && self.patch.status.is_none()
            && self.patch.progress.is_none()
            && self.patch.score.is_none()
            && self.patch.repeat.is_none()
            && !self.is_playback()
    }

    fn original_entry_id(&self) -> Option<i64> {
        self.base
            .as_ref()
            .and_then(|base| base.id)
            .or_else(|| self.rejected_progress.as_ref().map(|write| write.id))
    }

    fn identity_replaced_by(&self, current: Option<&ListEntry>) -> bool {
        let target = self
            .deletion_id
            .filter(|_| self.deleting)
            .or_else(|| self.original_entry_id());
        current
            .and_then(|entry| entry.id)
            .is_some_and(|id| Some(id) != target)
    }

    fn target_entry_id(&self) -> Option<i64> {
        if self.deleting {
            return self.deletion_id;
        }
        if let Some(target) = self.patch.review_target.filter(|_| self.conflict) {
            return target.entry_id;
        }
        self.original_entry_id()
    }

    fn review_target_changed(&self, current: Option<&ListEntry>) -> bool {
        self.error.as_deref() == Some(ENTRY_REPLACED) && self.patch.review_target.is_none()
            || self.target_entry_id() != current.and_then(|entry| entry.id)
    }

    fn mark_entry_replaced(&mut self, replacement: Option<&ListEntry>) {
        let entry_id = replacement.and_then(|entry| entry.id);
        if self.deleting {
            // The new revision must be reviewed before this ID can be sent.
            self.deletion_id = entry_id;
        } else {
            self.patch.review_target = Some(ReviewTarget { entry_id });
            self.patch.review_status = None;
        }
        self.conflict = true;
        self.error = Some(ENTRY_REPLACED.into());
        self.retry_error = None;
        self.missing_media = false;
    }

    pub(crate) fn mark_media_missing(&mut self) {
        self.conflict = true;
        self.missing_media = true;
        self.error = Some("This anime was removed or merged on AniList. Your saved change is retained here until you discard it.".into());
        self.retry_error = None;
    }

    pub(crate) fn record_retry_error(&mut self, error: &str) {
        if self.conflict {
            self.retry_error = Some(error.into());
        } else {
            self.error = Some(error.into());
        }
    }

    fn record_conflict(&mut self, error: String) {
        if self.error.as_deref() == Some(ENTRY_REPLACED) {
            self.retry_error = Some(error);
        } else {
            self.error = Some(error);
            self.retry_error = None;
        }
        self.conflict = true;
    }

    fn needs_score_correction(&self, format: Option<&str>) -> bool {
        self.patch.score.is_some_and(|score| score != 0.0)
            && (!known_score_format(self.score_format.as_deref())
                || self.score_format.as_deref() != format)
    }

    fn excessive_progress(&self, total: Option<i64>) -> bool {
        let total = total.or(self.rejected_total);
        self.progress_for_total(total)
            .zip(total)
            .is_some_and(|(progress, total)| progress > total)
    }

    fn forced_replacement_limit(&self, total: Option<i64>) -> Option<i64> {
        if !self.conflict || self.error.as_deref() != Some(ENTRY_REPLACED) {
            return None;
        }
        let target = self.patch.review_target?;
        let rejected = self.blocked_progress(total, self.progress_for_total(total))?;
        if !rejected.forced_completion() || target.entry_id.is_some_and(|id| id != rejected.id) {
            return None;
        }
        Some(total.unwrap_or(rejected.progress).saturating_sub(1).max(0))
    }

    fn correct_replacement(
        &mut self,
        patch: &Patch,
        format: Option<String>,
        total: Option<i64>,
        current: Option<&ListEntry>,
    ) -> Result<()> {
        if let Some(score) = patch.score {
            anyhow::ensure!(
                self.needs_score_correction(format.as_deref()),
                ENTRY_REPLACED
            );
            anyhow::ensure!(
                score == 0.0 || known_score_format(format.as_deref()),
                SCORE_FORMAT_ERROR
            );
            let (max, scale) = match format.as_deref() {
                Some("POINT_3") => (3.0, 1.0),
                Some("POINT_5") => (5.0, 1.0),
                Some("POINT_10") => (10.0, 1.0),
                Some("POINT_10_DECIMAL") => (10.0, 10.0),
                _ => (100.0, 1.0),
            };
            anyhow::ensure!(
                (0.0..=max).contains(&score) && (score * scale).fract() == 0.0,
                "Enter a score in your current AniList format."
            );
            self.score_format = format;
        }
        if let Some(progress) = patch.progress {
            let forced = self.forced_replacement_limit(total).is_some();
            anyhow::ensure!(forced || self.excessive_progress(total), ENTRY_REPLACED);
            if let Some(error) = correction_error(progress, total.or(self.rejected_total)) {
                anyhow::bail!(error);
            }
            let reopening = patch.status.as_deref() == Some("CURRENT")
                && crate::commands::reopens_completed(current, total, progress);
            let progress_only = match &patch.automatic_completion {
                Some(completion) => completion.repeat.is_none(),
                None => (patch.status.is_none() || reopening) && patch.repeat.is_none(),
            };
            anyhow::ensure!(progress_only, ENTRY_REPLACED);
            if forced {
                anyhow::ensure!(!self.review_target_changed(current), ENTRY_REPLACED);
                anyhow::ensure!(
                    self.blocked_progress(total, Some(progress)).is_none()
                        && patch.automatic_completion.is_none(),
                    FORCED_COMPLETION
                );
                // Reopening a completed snapshot infers CURRENT even for a saved rewatch.
                let correction = Patch {
                    status: self.patch.status.clone(),
                    progress: Some(progress),
                    score: patch.score,
                    ..Default::default()
                };
                self.merge_entry_patch(&correction, None, total);
            } else {
                self.merge_entry_patch(patch, None, total);
            }
        } else {
            anyhow::ensure!(
                patch.score.is_some() && patch.status.is_none() && patch.repeat.is_none(),
                ENTRY_REPLACED
            );
            self.patch.score = patch.score;
        }
        self.retry_error = None;
        Ok(())
    }

    fn summary_error(&self, format: Option<&str>, total: Option<i64>) -> Option<String> {
        let error = self.error.as_ref().or(self.retry_error.as_ref());
        if self.deleting {
            return Some(match (error.map(String::as_str), self.deletion_id) {
                (Some(ENTRY_REPLACED), Some(id)) => format!(
                    "Removal is pending. AniList replaced this entry. Send saved change removes the new entry #{id}. Keep AniList version cancels removal."
                ),
                (Some(message), _) if message.starts_with(REMOVAL_REVIEW) => message.to_owned(),
                (Some(message), _) => format!("{REMOVAL_REVIEW} {message}"),
                (None, _) => REMOVAL_REVIEW.into(),
            });
        }
        let mut message = error.cloned().unwrap_or_default();
        if message == ENTRY_REPLACED
            && self
                .patch
                .review_target
                .is_some_and(|t| t.entry_id.is_none())
        {
            message = "AniList no longer has this list entry. Send saved change adds it again. Keep AniList version leaves it removed.".into();
        }
        if self.needs_score_correction(format) && !message.contains(SCORE_FORMAT_ERROR) {
            if !message.is_empty() {
                message.push(' ');
            }
            message.push_str(SCORE_FORMAT_ERROR);
        }
        if self.error.as_deref() == Some(ENTRY_REPLACED) && self.excessive_progress(total) {
            message.push(' ');
            message.push_str(PROGRESS_EXCEEDS_TOTAL);
        } else if self.forced_replacement_limit(total).is_some() {
            message.push(' ');
            message.push_str(FORCED_COMPLETION);
        }
        (!message.is_empty()).then_some(message)
    }

    pub(crate) fn saved_media(&self, total: Option<Option<i64>>) -> Option<crate::Media> {
        let mut media = self.base.as_ref()?.media.as_ref()?.clone();
        if !media.has_metadata() {
            return None;
        }
        media.episodes = total.unwrap_or_else(|| media.episodes.filter(|total| *total > 0));
        Some(media)
    }

    fn is_playback(&self) -> bool {
        self.playback || self.patch.playback.is_some()
    }

    fn playback_baseline(&self) -> Option<ListEntry> {
        if self.patch.playback.is_none() && (!self.playback || self.base.is_none()) {
            return None;
        }
        let mut base = self
            .base
            .as_ref()
            .map_or_else(ListEntry::default, |base| ListEntry {
                id: base.id,
                status: base.status.clone(),
                progress: base.progress,
                repeat: base.repeat,
                updated_at: base.updated_at,
                ..Default::default()
            });
        if let Some(playback) = &self.patch.playback {
            if let Some(status) = &playback.prior_status {
                base.status.clone_from(status);
            }
            base.progress = playback.prior_progress.unwrap_or(base.progress);
            base.repeat = playback.prior_repeat.unwrap_or(base.repeat);
        }
        Some(base)
    }

    fn apply_playback_total(&mut self, total: Option<i64>) {
        if let Some((status, repeat)) = self.playback_fields(total) {
            self.patch.status = status;
            self.patch.repeat = repeat;
        }
    }

    fn playback_fields(&self, total: Option<i64>) -> Option<(Option<String>, Option<i64>)> {
        let base = self.playback_baseline()?;
        let progress = self.patch.progress?;
        let Some(playback) = &self.patch.playback else {
            return Some(crate::commands::playback_fields(&base, total, progress));
        };
        // Clamped prompts and manual edits away from completed skip automatic completion.
        let (status, repeat) = if (playback.episode != progress && total == Some(progress))
            || (playback.manual_status && self.patch.status.as_deref() != Some("COMPLETED"))
        {
            (None, None)
        } else {
            crate::commands::playback_fields(&base, total, progress)
        };
        Some((
            if playback.manual_status {
                self.patch.status.clone()
            } else {
                status.or_else(|| playback.prior_status.clone())
            },
            if playback.manual_repeat {
                self.patch.repeat
            } else {
                repeat.or(playback.prior_repeat)
            },
        ))
    }

    fn merge_entry_patch(&mut self, patch: &Patch, episode: Option<i64>, total: Option<i64>) {
        self.apply_playback_total(total);
        let explicit_completion = self.merge_explicit_completion(patch, episode, total);
        self.merge_automatic_completion(patch, episode, total);
        if let Some(episode) = episode {
            let playback = self.patch.playback.get_or_insert_with(|| {
                if self.playback {
                    PlaybackProgress::default()
                } else {
                    PlaybackProgress {
                        prior_status: self.patch.status.clone(),
                        prior_progress: self.patch.progress,
                        prior_repeat: self.patch.repeat,
                        ..Default::default()
                    }
                }
            });
            // A clamped prompt advances only progress. Keep the previous playback edits.
            let clamped = patch.progress.is_some_and(|progress| episode != progress);
            if clamped {
                playback.prior_progress = self.patch.progress;
            }
            if clamped || playback.manual_status {
                playback.prior_status.clone_from(&self.patch.status);
                playback.manual_status = false;
            }
            if clamped || playback.manual_repeat {
                playback.prior_repeat = self.patch.repeat;
                playback.manual_repeat = false;
            }
            playback.episode = episode;
            self.playback = false;
        } else if patch.progress.is_some() || patch.status.as_deref() == Some("COMPLETED") {
            let unwind = patch
                .progress
                .is_some_and(|progress| Some(progress) != total)
                || patch
                    .status
                    .as_deref()
                    .is_some_and(|status| status != "COMPLETED");
            if unwind {
                if let Some(playback) = &self.patch.playback {
                    if !playback.manual_status {
                        self.patch.status.clone_from(&playback.prior_status);
                    }
                    if !playback.manual_repeat {
                        self.patch.repeat = playback.prior_repeat;
                    }
                } else if self.playback {
                    self.patch.status = None;
                    self.patch.repeat = None;
                }
            }
            self.patch.playback = None;
            self.playback = false;
        } else if self.is_playback() && (patch.status.is_some() || patch.repeat.is_some()) {
            let playback = self.patch.playback.get_or_insert_with(|| PlaybackProgress {
                episode: self.patch.progress.unwrap_or_default(),
                ..Default::default()
            });
            playback.manual_status |= patch.status.is_some();
            playback.manual_repeat |= patch.repeat.is_some();
            self.playback = false;
        }
        self.patch.merge(patch);
        self.patch.review_status = None;
        self.patch.explicit_completion = explicit_completion;
        if let Some(completion) = &self.patch.explicit_completion {
            (self.patch.progress, self.patch.repeat) = completion.values(total);
        }
        self.apply_playback_total(total);
    }

    fn merge_explicit_completion(
        &mut self,
        patch: &Patch,
        episode: Option<i64>,
        total: Option<i64>,
    ) -> Option<ExplicitCompletion> {
        if let Some(mut completion) = patch.explicit_completion.clone() {
            let previous = self.patch.explicit_completion.as_ref();
            let previous_progress = previous.map_or(self.patch.progress, |intent| intent.progress);
            let previous_repeat = if let Some(previous) = previous {
                previous.prior_repeat
            } else if let Some(automatic) = &self.patch.automatic_completion {
                automatic.repeat
            } else if let Some(playback) = &self.patch.playback {
                if playback.manual_repeat {
                    self.patch.repeat
                } else {
                    playback.prior_repeat
                }
            } else if self.playback || self.allows_completion_adjustment() {
                None
            } else {
                self.patch.repeat
            };
            completion.progress = completion.progress.or(previous_progress
                .filter(|_| previous.is_some() || !self.allows_completion_adjustment()));
            completion.repeat = completion
                .repeat
                .or_else(|| previous.and_then(|p| p.repeat));
            completion.prior_repeat = previous_repeat;
            completion.rewatch = completion
                .rewatch
                .or_else(|| previous.and_then(|p| p.rewatch))
                .or_else(|| self.inferred_rewatch(total));
            return Some(completion);
        }
        if let Some(mut previous) = self.patch.explicit_completion.take() {
            if episode.is_none() && patch.status.is_none() {
                previous.progress = patch
                    .progress
                    .map(|progress| progress.max(0))
                    .or(previous.progress);
                previous.repeat = patch.repeat.or(previous.repeat);
                if patch.repeat.is_some()
                    || patch.progress.is_some()
                        && (total.is_none() || self.patch.legacy_completion_review)
                {
                    previous.legacy_repeat = None;
                }
                return Some(previous);
            }
            self.patch.progress = previous.progress;
            self.patch.repeat = previous.repeat.or(previous.prior_repeat);
            return None;
        }
        if self.allows_completion_adjustment()
            && (episode.is_some()
                || patch.status.is_some()
                || patch.progress.is_some()
                || patch.repeat.is_some())
        {
            let known = total.is_some() && !self.patch.legacy_completion_review;
            if episode.is_none() && patch.status.is_none() {
                let mut edited = ExplicitCompletion::new(patch.progress, patch.repeat, None);
                if known && patch.repeat.is_none() {
                    edited.legacy_repeat = self.patch.repeat;
                }
                return Some(edited);
            }
            if !known || self.patch.progress.is_some() && self.patch.progress != total {
                // Superseding an obsolete finale must not turn its old values into literal edits.
                self.patch.progress = None;
                self.patch.repeat = None;
            }
        }
        None
    }

    fn inferred_rewatch(&self, total: Option<i64>) -> Option<(i64, i64)> {
        if self.patch.status.as_deref() != Some("COMPLETED") {
            return None;
        }
        let (progress, repeat) = if let Some(automatic) = &self.patch.automatic_completion {
            if total != self.patch.progress {
                return None;
            }
            let baseline = self.patch.completion_baseline.as_ref();
            let base = self.base.as_ref();
            let status = automatic
                .status
                .as_deref()
                .or_else(|| baseline.map(|entry| entry.status.as_str()))
                .or_else(|| base.map(|entry| entry.status.as_str()));
            if status != Some("REPEATING") {
                return None;
            }
            (
                baseline
                    .and_then(|entry| entry.progress)
                    .or_else(|| base.map(|entry| entry.progress))?,
                automatic
                    .repeat
                    .or_else(|| baseline.map(|entry| entry.repeat))
                    .or_else(|| base.map(|entry| entry.repeat))?,
            )
        } else {
            let base = self.playback_baseline()?;
            if base.status != "REPEATING"
                || self
                    .patch
                    .playback
                    .as_ref()
                    .is_some_and(|playback| playback.manual_repeat)
            {
                return None;
            }
            (base.progress, base.repeat)
        };
        (Some(repeat.saturating_add(1).min(1000)) == self.patch.repeat
            && self
                .patch
                .progress
                .is_some_and(|episode| progress < episode))
        .then_some((progress, repeat))
    }

    fn merge_automatic_completion(
        &mut self,
        patch: &Patch,
        episode: Option<i64>,
        total: Option<i64>,
    ) {
        let previous = self.patch.automatic_completion.take();
        if let Some(completion) = &patch.automatic_completion {
            let fallback = previous.unwrap_or_else(|| match &self.patch.playback {
                Some(playback) => AutomaticCompletion {
                    status: if playback.manual_status {
                        self.patch.status.clone()
                    } else {
                        playback.prior_status.clone()
                    },
                    repeat: if playback.manual_repeat {
                        self.patch.repeat
                    } else {
                        playback.prior_repeat
                    },
                },
                None if self.playback => AutomaticCompletion::default(),
                None => AutomaticCompletion {
                    status: self.patch.status.clone(),
                    repeat: self.patch.repeat,
                },
            });
            self.patch.automatic_completion = Some(AutomaticCompletion {
                status: fallback.status,
                repeat: completion.repeat.or(fallback.repeat),
            });
        } else if let Some(mut previous) = previous {
            if episode.is_none()
                && patch.status.is_none()
                && (patch.progress.is_none() || patch.progress == self.patch.progress)
            {
                previous.repeat = patch.repeat.or(previous.repeat);
                self.patch.automatic_completion = Some(previous);
            } else if patch.status.as_deref() != Some("COMPLETED")
                || patch
                    .progress
                    .is_some_and(|progress| Some(progress) != total)
                || total != self.patch.progress
            {
                self.patch.status = previous.status;
                self.patch.repeat = previous.repeat;
            }
        }
    }

    // The recorded episode stays fixed when AniList changes the finale.
    pub(crate) fn refresh_playback_total(
        &mut self,
        state: &AppState,
        remote: Option<i64>,
    ) -> Result<bool, String> {
        if !self.is_playback() {
            return Ok(true);
        }
        let total = match remote {
            Some(total) => Some(total),
            None => state
                .db
                .episode_total(self.media_id)
                .map_err(|e| e.to_string())?,
        };
        self.apply_playback_total(total);
        Ok(self
            .patch
            .progress
            .zip(total)
            .is_none_or(|(episode, total)| episode <= total))
    }

    fn allows_completion_adjustment(&self) -> bool {
        !self.is_playback()
            && self.patch.automatic_completion.is_none()
            && self.patch.status.as_deref() == Some("COMPLETED")
    }

    fn has_unverified_completion_values(&self) -> bool {
        self.allows_completion_adjustment()
            && self.patch.explicit_completion.as_ref().map_or_else(
                || self.patch.progress.is_some() || self.patch.repeat.is_some(),
                |intent| intent.legacy_repeat.is_some(),
            )
    }

    fn snapshot_progress(&self, snapshot: &CompletionBaseline) -> Option<i64> {
        snapshot.progress.or_else(|| {
            self.base
                .as_ref()
                .filter(|base| {
                    base.id == Some(snapshot.id)
                        && snapshot.updated_at.is_some()
                        && base.updated_at == snapshot.updated_at
                })
                .map(|base| base.progress)
        })
    }

    fn progress_for_total(&self, total: Option<i64>) -> Option<i64> {
        if self.allows_completion_adjustment() {
            return self.completion_values(total).0;
        }
        self.patch.progress
    }

    fn completion_values(&self, total: Option<i64>) -> (Option<i64>, Option<i64>) {
        if let Some(completion) = &self.patch.explicit_completion {
            completion.values(total)
        } else {
            // Legacy completions did not distinguish entered values from the cached finale.
            (total, self.patch.repeat.filter(|_| total.is_some()))
        }
    }

    fn projected_completion_repeat(&self) -> Option<i64> {
        self.patch
            .explicit_completion
            .as_ref()
            .map_or(self.patch.repeat, |intent| {
                intent.projected_repeat().or(intent.legacy_repeat)
            })
    }

    fn replay_total(
        &self,
        db: &Db,
        reported: anilist::ReportedEpisodes,
    ) -> Result<Option<i64>, String> {
        if let Some(total) = reported {
            Ok(total)
        } else {
            db.episode_total(self.media_id).map_err(|e| e.to_string())
        }
    }

    fn replay_at_total(
        &self,
        remote: Option<&ListEntry>,
        fresh_total: Option<i64>,
        total: Option<i64>,
    ) -> Self {
        let mut replay = self.clone();
        replay.patch.apply_completion_total(total);
        replay.apply_playback_total(total);
        if replay.allows_completion_adjustment() {
            replay.patch.repeat = self.completion_values(total).1;
        }
        replay.reopen_after_lookup(remote, fresh_total, total);
        replay
    }

    fn reopen_after_lookup(
        &mut self,
        remote: Option<&ListEntry>,
        fresh_total: Option<i64>,
        total: Option<i64>,
    ) {
        if self.patch.status.is_some() {
            return;
        }
        let clamped_base = self.base.as_ref().filter(|base| {
            self.rejected_progress.as_ref().is_some_and(|rejected| {
                rejected.clamped_active_entry(base)
                    && remote.is_some_and(|entry| rejected.matches_entry(entry))
            })
        });
        if let Some(base) = clamped_base {
            if self
                .patch
                .progress
                .is_some_and(|p| crate::commands::reopens_completed(remote, fresh_total, p))
            {
                self.patch.status = Some(base.status.clone());
            }
        } else {
            self.patch
                .reopen_completed(total, remote.or(self.base.as_ref()));
        }
    }

    fn progress_rejection(
        &self,
        remote: Option<&ListEntry>,
        total: Option<i64>,
        progress: Option<i64>,
    ) -> Option<&'static str> {
        let remote = remote?;
        self.blocked_progress(total, progress)
            .filter(|rejected| rejected.matches_entry(remote))
            .map(|_| anilist::IncompatibleEntryWrite::MESSAGE)
    }

    fn blocked_progress(
        &self,
        total: Option<i64>,
        progress: Option<i64>,
    ) -> Option<&anilist::IncompatibleEntryWrite> {
        let rejected = self.rejected_progress.as_ref()?;
        let total_increased = total
            .is_some_and(|total| total > rejected.total.flatten().unwrap_or(rejected.progress));
        let same_tuple = self.patch.status == rejected.requested_status
            && progress == rejected.requested_progress
            && !total_increased;
        let would_complete = rejected.forced_completion()
            && matches!(self.patch.status.as_deref(), Some("CURRENT" | "REPEATING"))
            && progress.is_some_and(|progress| progress >= total.unwrap_or(rejected.progress));
        let exceeds_clamp = total.is_none()
            && self
                .base
                .as_ref()
                .is_some_and(|base| rejected.clamped_active_entry(base))
            && progress.is_some_and(|p| p > rejected.progress);
        (same_tuple || would_complete || exceeds_clamp).then_some(rejected)
    }

    fn progress_write_rejection(&self) -> Option<&anilist::IncompatibleEntryWrite> {
        self.rejected_progress.as_ref().filter(|rejected| {
            let requested_status_matches = rejected
                .requested_status
                .as_ref()
                .is_none_or(|status| *status == rejected.status);
            rejected.requested_progress.is_some_and(|progress| {
                rejected.forced_completion()
                    || requested_status_matches && progress != rejected.progress
            })
        })
    }

    fn has_progress_conflict(&self) -> bool {
        self.conflict
            && match self.error.as_deref() {
                Some(PROGRESS_EXCEEDS_TOTAL | crate::commands::EPISODE_EXCEEDS_TOTAL) => true,
                Some(anilist::IncompatibleEntryWrite::MESSAGE) => {
                    self.progress_write_rejection().is_some()
                }
                _ => false,
            }
    }

    fn record_progress_conflict(&mut self, error: &str, total: Option<i64>) -> bool {
        let update_error =
            !self.conflict || self.has_progress_conflict() && self.error.as_deref() != Some(error);
        if update_error {
            self.conflict = true;
            self.error = Some(error.into());
            self.retry_error = None;
        }
        let total = total.or(self.rejected_total);
        let changed = update_error || total != self.rejected_total;
        self.rejected_total = total;
        changed
    }

    fn overshoot_total(
        &self,
        progress: Option<i64>,
        remote_total: Option<i64>,
        cached_total: Option<i64>,
    ) -> Option<i64> {
        remote_total
            .or(self
                .rejected_total
                .map(|total| cached_total.unwrap_or(total)))
            .filter(|total| progress.is_some_and(|progress| progress > *total))
    }

    pub(crate) fn record_incompatible_write(
        &mut self,
        mut rejected: anilist::IncompatibleEntryWrite,
        total: Option<i64>,
    ) {
        rejected.total = rejected.total.or(total.map(Some));
        self.record_conflict(rejected.to_string());
        self.patch.review_target = Some(ReviewTarget {
            entry_id: Some(rejected.id),
        });
        self.rejected_progress = (!rejected.score_or_repeat_only).then_some(rejected);
    }
}

#[derive(Debug)]
pub(crate) struct DamagedPending;

impl std::fmt::Display for DamagedPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("This saved change is damaged. Choose Keep AniList version to discard it.")
    }
}

impl std::error::Error for DamagedPending {}

pub(crate) fn parse_pending(media_id: i64, payload: &[u8]) -> Result<Pending, DamagedPending> {
    let mut pending: Pending = serde_json::from_slice(payload).map_err(|_| DamagedPending)?;
    if pending.media_id != media_id
        || pending
            .base
            .as_ref()
            .is_some_and(|entry| entry.media_id != media_id)
    {
        return Err(DamagedPending);
    }
    let patch = &mut pending.patch;
    let (rejected, requested) = match &mut pending.rejected_progress {
        Some(write) => (Some(&mut write.status), write.requested_status.as_mut()),
        None => (None, None),
    };
    for status in [
        patch.status.as_mut(),
        pending.base.as_mut().map(|entry| &mut entry.status),
        patch
            .automatic_completion
            .as_mut()
            .and_then(|c| c.status.as_mut()),
        patch
            .playback
            .as_mut()
            .and_then(|p| p.prior_status.as_mut()),
        patch.completion_baseline.as_mut().map(|b| &mut b.status),
        patch.review_status.as_mut().and_then(|r| r.status.as_mut()),
        rejected,
        requested,
    ]
    .into_iter()
    .flatten()
    {
        let canonical = crate::commands::parse_status(status)
            .map_err(|_| DamagedPending)?
            .as_str();
        if status != canonical {
            *status = canonical.into();
        }
    }
    pending.patch.legacy_completion_review |= match pending.error.as_deref() {
        Some(LEGACY_COMPLETION_UNKNOWN) => true,
        // Older rows could replace their completion review with a score error.
        Some(SCORE_BASELINE_ERROR | SCORE_FORMAT_ERROR) => {
            pending.has_unverified_completion_values()
        }
        _ => false,
    };
    Ok(pending)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AbsentCorrection {
    pub episodes: Option<i64>,
    pub score_format: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PendingChange {
    pub account_id: i64,
    pub media_id: i64,
    pub target_entry_id: Option<i64>,
    pub absent_correction: Option<AbsentCorrection>,
    pub revision: String,
    pub title: String,
    pub progress: Option<i64>,
    pub needs_progress_correction: bool,
    pub status: Option<String>,
    pub score: Option<f64>,
    pub needs_score_correction: bool,
    pub repeat: Option<i64>,
    pub error: Option<String>,
    pub conflict: bool,
    pub deleting: bool,
    pub damaged: bool,
    pub missing_media: bool,
}

impl PendingChange {
    pub fn matches_action(&self, displayed: &Self, keep_local: bool) -> bool {
        self.account_id == displayed.account_id
            && self.media_id == displayed.media_id
            && self.target_entry_id == displayed.target_entry_id
            && self.revision == displayed.revision
            && self.deleting == displayed.deleting
            && self.damaged == displayed.damaged
            && self.conflict
            && (!keep_local
                || !self.missing_media
                    && !self.damaged
                    && self.absent_correction == displayed.absent_correction
                    && self.needs_progress_correction == displayed.needs_progress_correction
                    && self.needs_score_correction == displayed.needs_score_correction
                    && (self.progress, &self.status, self.score, self.repeat)
                        == (
                            displayed.progress,
                            &displayed.status,
                            displayed.score,
                            displayed.repeat,
                        ))
    }

    fn check_patch(&self, progress: Option<i64>, patch: &Patch) -> Result<(), String> {
        if (self.progress, &self.status, self.score, self.repeat)
            != (progress, &patch.status, patch.score, patch.repeat)
        {
            return Err(PENDING_CHANGED.into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WatchHistoryItem {
    pub id: i64,
    pub path: String,
    pub media_id: i64,
    pub episode: i64,
    pub watched_at: i64,
    pub title: String,
}

pub(crate) fn account_id(db: &Db) -> Option<i64> {
    db.get_setting("anilist_user_id")
        .ok()
        .flatten()?
        .parse()
        .ok()
        .filter(|id| *id > 0)
}

fn row_title(row: &rusqlite::Row<'_>, start: usize, id: i64) -> rusqlite::Result<String> {
    Ok(cached_title(row, start)?.unwrap_or_else(|| format!("#{id}")))
}

fn cached_title(row: &rusqlite::Row<'_>, start: usize) -> rusqlite::Result<Option<String>> {
    for index in start..start + 3 {
        if let Some(title) = row.get::<_, Option<String>>(index)? {
            if !title.trim().is_empty() {
                return Ok(Some(title));
            }
        }
    }
    Ok(None)
}

const HISTORY_FIRST_PAGE: &str = "SELECT h.id,h.path,h.media_id,h.episode,h.watched_at,
     m.title_english,m.title_romaji,m.title_native
     FROM watch_history h LEFT JOIN media m ON m.id = h.media_id
     WHERE h.account_id = ? ORDER BY h.id DESC LIMIT ?";

const HISTORY_BEFORE_PAGE: &str = "SELECT h.id,h.path,h.media_id,h.episode,h.watched_at,
     m.title_english,m.title_romaji,m.title_native
     FROM watch_history h LEFT JOIN media m ON m.id = h.media_id
     WHERE h.account_id = ? AND h.id < ? ORDER BY h.id DESC LIMIT ?";

impl Db {
    pub(crate) fn write_completion_baselines(tx: &rusqlite::Transaction<'_>) -> Result<()> {
        // The remote snapshot and the fields hidden by its local overlay must land together.
        let mut candidates = tx.prepare(
            "WITH baselines AS MATERIALIZED (
                SELECT p.media_id, p.account_id, CAST(p.payload AS BLOB) AS raw,
                    COALESCE(p.payload -> '$.patch.completion_baseline', 'null') AS previous,
                    CASE WHEN e.entry_id IS NOT NULL THEN json_object(
                        'id', e.entry_id, 'updated_at', e.updated_at,
                        'status', e.status, 'progress', e.progress, 'repeat', e.repeat) ELSE 'null' END AS baseline
                FROM pending_change p LEFT JOIN list_entry e ON e.media_id = p.media_id
                WHERE p.account_id = (SELECT value FROM settings WHERE key = 'anilist_user_id')
                  AND CASE WHEN json_valid(p.payload) THEN
                      json_extract(p.payload, '$.playback') = 1
                      OR json_type(p.payload, '$.patch.playback') = 'object'
                      OR json_type(p.payload, '$.patch.automatic_completion') = 'object'
                      OR json_type(p.payload, '$.patch.explicit_completion') = 'object'
                      OR (
                          COALESCE(json_extract(p.payload, '$.deleting'), 0) = 0
                          AND COALESCE(json_extract(p.payload, '$.missing_media'), 0) = 0
                          AND json_extract(p.payload, '$.patch.status') = 'COMPLETED'
                      )
                  END
             )
             SELECT media_id, account_id, raw, baseline FROM baselines WHERE previous IS NOT baseline",
        )?;
        let mut rows = candidates.query([])?;
        let mut updates = Vec::new();
        while let Some(row) = rows.next()? {
            let media_id = row.get(0)?;
            // Replacing a damaged baseline could turn an unreadable row into a live edit.
            if parse_pending(media_id, row.get_ref(2)?.as_blob()?).is_ok() {
                updates.push((row.get::<_, String>(3)?, row.get::<_, i64>(1)?, media_id));
            }
        }
        let mut update = tx.prepare_cached(
            "UPDATE pending_change SET payload = json_set(payload,
                '$.patch.completion_baseline', json(?), '$.revision', lower(hex(randomblob(16))))
             WHERE account_id = ? AND media_id = ?",
        )?;
        for change in updates {
            anyhow::ensure!(
                update.execute(change)? == 1,
                "A saved completion baseline was not updated"
            );
        }
        Ok(())
    }

    pub(crate) fn pending(&self, account: i64) -> Result<Vec<Pending>> {
        let conn = self.0.lock();
        let mut stmt = conn
            .prepare("SELECT media_id, CAST(payload AS BLOB) FROM pending_change WHERE account_id = ? ORDER BY media_id")?;
        let mut rows = stmt.query([account])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            if let Ok(change) = parse_pending(row.get(0)?, row.get_ref(1)?.as_blob()?) {
                pending.push(change);
            }
        }
        Ok(pending)
    }

    fn pending_background_ids(&self, account: i64, after: Option<i64>) -> Result<Vec<i64>> {
        let conn = self.0.lock();
        let mut ids = Vec::with_capacity(10);
        let queries: &[&str] = if after.is_some() {
            &[
                "SELECT media_id, CAST(payload AS BLOB) FROM pending_change WHERE account_id = ? AND media_id > ? ORDER BY media_id",
                "SELECT media_id, CAST(payload AS BLOB) FROM pending_change WHERE account_id = ? AND media_id <= ? ORDER BY media_id",
            ]
        } else {
            &["SELECT media_id, CAST(payload AS BLOB) FROM pending_change WHERE account_id = ? ORDER BY media_id"]
        };
        for query in queries {
            let mut stmt = conn.prepare(query)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(
                [account].into_iter().chain(after),
            ))?;
            while let Some(row) = rows.next()? {
                let Ok(pending) = parse_pending(row.get(0)?, row.get_ref(1)?.as_blob()?) else {
                    continue;
                };
                if !pending.conflict {
                    ids.push(pending.media_id);
                    if ids.len() == 10 {
                        return Ok(ids);
                    }
                }
            }
        }
        Ok(ids)
    }

    pub(crate) fn pending_change(&self, account: i64, media_id: i64) -> Result<Option<Pending>> {
        Self::read_pending(&self.0.lock(), account, media_id)
    }

    fn read_pending(
        conn: &rusqlite::Connection,
        account: i64,
        media_id: i64,
    ) -> Result<Option<Pending>> {
        let payload = conn
            .query_row(
                "SELECT CAST(payload AS BLOB) FROM pending_change WHERE account_id = ? AND media_id = ?",
                [account, media_id],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()?;
        Ok(payload
            .map(|payload| parse_pending(media_id, &payload))
            .transpose()?)
    }

    pub(crate) fn put_pending(&self, account: i64, pending: &Pending) -> Result<()> {
        self.put_pending_with_retry_position(account, pending, false)
    }

    pub(crate) fn put_pending_with_retry_position(
        &self,
        account: i64,
        pending: &Pending,
        advance: bool,
    ) -> Result<()> {
        self.durable_write(|tx| {
            Self::write_pending(tx, account, pending)?;
            if advance {
                Self::write_retry_position(tx, account, pending.media_id)?;
            }
            Ok(())
        })
    }

    fn write_retry_position(
        tx: &rusqlite::Transaction<'_>,
        account: i64,
        media_id: i64,
    ) -> Result<()> {
        let written = tx
            .execute(
                "INSERT OR REPLACE INTO settings (key,value) VALUES (?,?)",
                [retry_cursor_key(account), media_id.to_string()],
            )
            .map_err(|e| anyhow::anyhow!("Could not save the sync retry position: {e}"))?;
        anyhow::ensure!(written == 1, "Could not save the sync retry position");
        Ok(())
    }

    pub(crate) fn write_pending(
        conn: &rusqlite::Connection,
        account: i64,
        pending: &Pending,
    ) -> Result<()> {
        let written = conn.execute(
            "INSERT OR REPLACE INTO pending_change (account_id,media_id,payload)
             VALUES (?,?,json_set(?, '$.revision', lower(hex(randomblob(16)))))",
            rusqlite::params![account, pending.media_id, serde_json::to_string(pending)?],
        )?;
        anyhow::ensure!(written == 1, "the pending change was not saved");
        Ok(())
    }

    pub(crate) fn remove_pending(&self, account: i64, media_id: i64) -> Result<()> {
        self.durable_write(|tx| Self::delete_pending_from(tx, account, media_id))
    }

    pub(crate) fn delete_pending_from(
        conn: &rusqlite::Connection,
        account: i64,
        media_id: i64,
    ) -> Result<()> {
        let removed = conn.execute(
            "DELETE FROM pending_change WHERE account_id = ? AND media_id = ?",
            [account, media_id],
        )?;
        anyhow::ensure!(
            removed == 1 || Self::read_pending(conn, account, media_id)?.is_none(),
            "the pending change was not removed"
        );
        Ok(())
    }

    fn write_pending_acknowledgement(
        conn: &rusqlite::Connection,
        account: i64,
        entry: &ListEntry,
    ) -> Result<()> {
        if let Some(mut pending) = Self::read_pending(conn, account, entry.media_id)? {
            pending.base = Some(entry.clone());
            pending.patch = Patch::default();
            pending.deleting = false;
            pending.deletion_id = None;
            pending.playback = false;
            pending.conflict = false;
            pending.missing_media = false;
            pending.error = None;
            pending.retry_error = None;
            pending.rejected_progress = None;
            pending.rejected_total = None;
            Self::write_pending(conn, account, &pending)?;
        }
        Ok(())
    }

    pub(crate) fn mark_acknowledged_pending(&self, account: i64, entry: &ListEntry) -> Result<()> {
        self.durable_write(|tx| Self::write_pending_acknowledgement(tx, account, entry))
    }

    pub(crate) fn cache_acknowledged_entry(
        &self,
        account: Option<i64>,
        entry: &mut ListEntry,
        confirmed_total: Option<i64>,
    ) -> Result<()> {
        let media_id = entry.media_id;
        let total = confirmed_total.map(Some);
        let cache = |tx: &rusqlite::Transaction<'_>, entry: &mut ListEntry| -> Result<()> {
            if entry.queued_creation.is_none() {
                entry.queued_creation = tx
                    .query_row(
                        "SELECT queued_creation FROM list_entry WHERE media_id = ? AND entry_id = ?",
                        rusqlite::params![entry.media_id, entry.id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .flatten();
            }
            Self::write_entry_with_creation(tx, entry, entry.queued_creation.as_deref())?;
            anyhow::ensure!(tx.changes() == 1, "the confirmed entry was not cached");
            Ok(())
        };
        let cached = self.durable_write_with_episode_total(media_id, total, |tx| {
            if let Some(account) = account {
                Self::write_pending_acknowledgement(tx, account, entry)?;
            }
            cache(tx, entry)
        });
        if let (Err(error), Some(account)) = (&cached, account) {
            if self
                .durable_write_with_episode_total(media_id, total, |tx| {
                    Self::delete_pending_from(tx, account, media_id)?;
                    cache(tx, entry)
                })
                .is_ok()
            {
                return Ok(());
            }
            // An entry cache failure must not make a confirmed mutation replayable.
            if let Err(settlement) = self
                .mark_acknowledged_pending(account, entry)
                .or_else(|_| self.remove_pending(account, media_id))
            {
                anyhow::bail!("{error}; could not settle the confirmed write: {settlement}");
            }
        }
        cached
    }

    pub fn record_watch(
        &self,
        account_id: i64,
        path: &str,
        media_id: i64,
        episode: i64,
    ) -> Result<()> {
        self.durable_write(|conn| {
            let now = chrono::Utc::now().timestamp();
            conn.execute(
                "INSERT INTO watch_history (account_id,path,media_id,episode,watched_at)
             SELECT ?,?,?,?,? WHERE NOT EXISTS (
                 SELECT 1 FROM watch_history WHERE account_id = ? AND path = ? AND media_id = ?
                 AND episode = ? AND watched_at > ?)",
                rusqlite::params![
                    account_id,
                    path,
                    media_id,
                    episode,
                    now,
                    account_id,
                    path,
                    media_id,
                    episode,
                    now - 300
                ],
            )?;
            Ok(())
        })
    }

    pub fn watch_history(
        &self,
        account: i64,
        limit: i64,
        before: Option<i64>,
    ) -> Result<Vec<WatchHistoryItem>> {
        let conn = self.0.lock();
        let mut stmt = conn.prepare(if before.is_some() {
            HISTORY_BEFORE_PAGE
        } else {
            HISTORY_FIRST_PAGE
        })?;
        let map_row = |r: &rusqlite::Row<'_>| {
            Ok(WatchHistoryItem {
                id: r.get(0)?,
                path: r.get(1)?,
                media_id: r.get(2)?,
                episode: r.get(3)?,
                watched_at: r.get(4)?,
                title: row_title(r, 5, r.get(2)?)?,
            })
        };
        let rows = match before {
            Some(before) => stmt.query_map(rusqlite::params![account, before, limit], map_row)?,
            None => stmt.query_map(rusqlite::params![account, limit], map_row)?,
        };
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

pub(crate) const SCORE_FORMAT_ERROR: &str = "The saved score format is unknown or changed. Re-enter the score in your current AniList format before syncing.";
const SCORE_BASELINE_ERROR: &str = "The saved score baseline cannot be compared in the current AniList format. Choose which version to keep.";

fn known_score_format(format: Option<&str>) -> bool {
    matches!(
        format,
        Some("POINT_100" | "POINT_10_DECIMAL" | "POINT_10" | "POINT_5" | "POINT_3")
    )
}

fn comparable_base_score(pending: &Pending, target_format: Option<&str>) -> Option<f64> {
    let score = pending.base.as_ref()?.score?;
    if score == 0.0 {
        return Some(0.0);
    }
    let from = pending.base_score_format.as_deref()?;
    let to = target_format?;
    match (from, to) {
        _ if from == to => Some(score),
        ("POINT_100", "POINT_10_DECIMAL")
            if (0.0..=100.0).contains(&score) && score.fract() == 0.0 =>
        {
            Some(score / 10.0)
        }
        ("POINT_10_DECIMAL", "POINT_100")
            if (0.0..=10.0).contains(&score) && (score * 10.0).round() / 10.0 == score =>
        {
            Some((score * 10.0).round())
        }
        // Coarse formats do not preserve the original score's precision.
        _ => None,
    }
}

#[cfg(test)]
pub(crate) fn stage(
    state: &AppState,
    media_id: i64,
    patch: Patch,
) -> Result<Option<(i64, Pending, bool)>> {
    let staged = prepare_entry(state, media_id, patch, None, None)?;
    if let Some((account, pending, _)) = &staged {
        state.db.put_pending(*account, pending)?;
    }
    Ok(staged)
}

pub(crate) fn prepare_entry(
    state: &AppState,
    media_id: i64,
    patch: Patch,
    playback_episode: Option<i64>,
    current: Option<&ListEntry>,
) -> Result<Option<(i64, Pending, bool)>> {
    prepare_entry_inner(state, media_id, patch, playback_episode, current, None)
}

pub(crate) fn prepare_entry_for_local(
    state: &AppState,
    media_id: i64,
    patch: Patch,
    playback_episode: Option<i64>,
    current: Option<&mut ListEntry>,
) -> Result<Option<(i64, Pending, bool)>> {
    prepare_entry_inner(state, media_id, patch, playback_episode, None, current)
}

fn prepare_entry_inner(
    state: &AppState,
    media_id: i64,
    patch: Patch,
    playback_episode: Option<i64>,
    remote_current: Option<&ListEntry>,
    local_current: Option<&mut ListEntry>,
) -> Result<Option<(i64, Pending, bool)>> {
    let Some(account) = account_id(&state.db) else {
        return Ok(None);
    };
    let existing = state
        .db
        .pending_change(account, media_id)?
        .filter(|pending| !pending.needs_cleanup_only());
    let already_pending = existing.is_some();
    let mut pending = match existing {
        Some(pending) => pending,
        None => Pending {
            media_id,
            deleting: false,
            deletion_id: None,
            base: state.db.get_entry(media_id)?,
            patch: Patch::default(),
            error: None,
            conflict: false,
            missing_media: false,
            score_format: None,
            playback: false,
            base_score_format: state.db.cached_user()?.and_then(|user| user.score_format),
            rejected_progress: None,
            retry_error: None,
            rejected_total: None,
        },
    };
    if pending.base.is_none() && pending.patch.creation_key.is_none() {
        pending.patch.creation_key = Some(state.db.0.lock().query_row(
            "SELECT lower(hex(randomblob(16)))",
            [],
            |row| row.get(0),
        )?);
    }
    if pending.deleting {
        anyhow::bail!(REMOVAL_PENDING);
    }
    if pending.missing_media {
        return Err(anyhow::anyhow!(
            "This anime was removed from AniList. Resolve its saved change before continuing."
        ));
    }
    let total = state.db.episode_total(media_id)?;
    let current = local_current.as_deref().or(remote_current);
    if pending.error.as_deref() == Some(ENTRY_REPLACED) {
        anyhow::ensure!(
            pending.conflict && playback_episode.is_none(),
            ENTRY_REPLACED
        );
        let format = state.db.cached_user()?.and_then(|user| user.score_format);
        pending.correct_replacement(&patch, format, total, current)?;
        return Ok(Some((account, pending, true)));
    }
    if pending.patch.review_target.is_none() {
        pending.patch.review_target = Some(ReviewTarget {
            entry_id: pending.original_entry_id(),
        });
    }
    let entering_dynamic_completion = (patch.automatic_completion.is_some()
        || patch.explicit_completion.is_some()
        || playback_episode.is_some()
        || (patch.status.as_deref() == Some("COMPLETED")
            && patch.progress.is_none()
            && pending.patch.progress.is_none()))
        && pending.patch.automatic_completion.is_none()
        && !pending.is_playback()
        && pending.patch.explicit_completion.is_none()
        && !pending.allows_completion_adjustment();
    if already_pending && entering_dynamic_completion {
        // A list refresh can advance the cached entry while an unrelated edit is queued.
        pending.patch.completion_baseline = current.and_then(|entry| {
            Some(CompletionBaseline {
                id: entry.id?,
                updated_at: entry.updated_at,
                status: entry.status.clone(),
                progress: Some(entry.progress),
                repeat: entry.repeat,
            })
        });
    }
    let previous_progress = pending.patch.progress;
    if patch.score.is_some() {
        pending.score_format = state.db.cached_user()?.and_then(|user| user.score_format);
        if pending.base.is_some()
            && comparable_base_score(&pending, pending.score_format.as_deref()).is_none()
        {
            pending.conflict = true;
            pending.error = Some(SCORE_BASELINE_ERROR.into());
            pending.retry_error = None;
        } else if matches!(
            pending.error.as_deref(),
            Some(SCORE_FORMAT_ERROR | SCORE_BASELINE_ERROR)
        ) {
            pending.conflict = false;
            pending.error = None;
            pending.retry_error = None;
        }
    }
    let previous = already_pending.then(|| {
        let mut previous = pending.clone();
        previous.apply_playback_total(total);
        previous
    });
    if !pending.is_playback() && pending.patch.progress.is_some() {
        pending.patch.reopen_completed(total, pending.base.as_ref());
    }
    pending.merge_entry_patch(&patch, playback_episode, total);
    let forced_completion = pending
        .rejected_progress
        .as_ref()
        .is_some_and(anilist::IncompatibleEntryWrite::forced_completion);
    if playback_episode.is_none()
        && (patch.progress.is_some() || forced_completion && patch.status.is_some())
        && pending.has_progress_conflict()
    {
        let rejected = pending.progress_write_rejection();
        let total = total
            .filter(|total| *total > 0)
            .or(pending.rejected_total)
            .or_else(|| rejected.and_then(|rejected| rejected.total.flatten()));
        let progress = pending.progress_for_total(total);
        let validate_total = total.filter(|_| {
            !forced_completion
                || !matches!(
                    pending.patch.status.as_deref(),
                    Some("CURRENT" | "REPEATING")
                )
        });
        if let Some(error) =
            progress.and_then(|progress| correction_error(progress, validate_total))
        {
            anyhow::bail!(error);
        }
        let corrected = forced_completion
            || if pending.error.as_deref() == Some(anilist::IncompatibleEntryWrite::MESSAGE) {
                rejected.is_some_and(|rejected| {
                    (pending.patch.status.as_ref(), progress)
                        != (
                            rejected.requested_status.as_ref(),
                            rejected.requested_progress,
                        )
                })
            } else {
                total.is_some() || progress < previous_progress
            };
        if corrected {
            pending.conflict = false;
            pending.error = None;
            pending.retry_error = None;
        }
    }
    pending.patch.legacy_completion_review = (pending.patch.legacy_completion_review
        || already_pending && total.is_none())
        && pending.has_unverified_completion_values();
    if pending.patch.legacy_completion_review && !pending.conflict {
        pending.record_conflict(LEGACY_COMPLETION_UNKNOWN.into());
    } else if !pending.patch.legacy_completion_review
        && pending.error.as_deref() == Some(LEGACY_COMPLETION_UNKNOWN)
    {
        pending.conflict = false;
        pending.error = None;
        pending.retry_error = None;
    }
    if let (Some(previous), Some(entry)) = (previous.as_ref(), local_current) {
        unwind_projected_entry(previous, &pending, entry);
    }
    if !pending.is_playback()
        && pending.patch.automatic_completion.is_none()
        && pending.patch.explicit_completion.is_none()
        && !pending.allows_completion_adjustment()
    {
        pending.patch.completion_baseline = None;
    }
    Ok(Some((account, pending, already_pending)))
}

fn unwind_projected_entry(previous: &Pending, pending: &Pending, entry: &mut ListEntry) {
    let snapshot = previous
        .patch
        .completion_baseline
        .as_ref()
        .filter(|base| entry.id == Some(base.id) && entry.updated_at == base.updated_at);
    let matches_base = snapshot.is_some()
        || previous.base.as_ref().map_or_else(
            || entry.id.is_none() && entry.queued_creation == previous.patch.creation_key,
            |base| entry.id == base.id && entry.updated_at == base.updated_at,
        );
    if !matches_base {
        return;
    }
    if (previous.patch.automatic_completion.is_some()
        || previous.patch.explicit_completion.is_some()
        || previous.is_playback())
        && pending.patch.automatic_completion.is_none()
        && pending.patch.explicit_completion.is_none()
        && !pending.is_playback()
        && pending.patch.status.is_none()
        && Some(&entry.status) == previous.patch.status.as_ref()
    {
        entry.status = snapshot.map(|base| base.status.clone()).unwrap_or_else(|| {
            previous
                .base
                .as_ref()
                .map_or_else(|| "CURRENT".into(), |base| base.status.clone())
        });
    }
    if (previous.patch.automatic_completion.is_some()
        || previous.allows_completion_adjustment()
        || previous.is_playback())
        && pending.patch.repeat.is_none()
        && Some(entry.repeat) == previous.projected_completion_repeat()
    {
        entry.repeat = snapshot.map_or_else(
            || previous.base.as_ref().map_or(0, |base| base.repeat),
            |base| base.repeat,
        );
    }
    if previous.allows_completion_adjustment()
        && previous
            .patch
            .explicit_completion
            .as_ref()
            .is_none_or(|intent| intent.progress.is_none())
        && pending.patch.progress.is_none()
        && !pending.allows_completion_adjustment()
    {
        let restored_progress = if let Some(base) = snapshot {
            previous.snapshot_progress(base)
        } else if let Some(base) = previous.base.as_ref() {
            Some(base.progress)
        } else {
            Some(0)
        };
        if let Some(progress) = restored_progress {
            entry.progress = progress;
        }
    }
}

fn correction_error(progress: i64, total: Option<i64>) -> Option<&'static str> {
    if !(0..=i64::from(i32::MAX)).contains(&progress) {
        Some("Progress must be between 0 and 2147483647")
    } else if total.is_some_and(|total| total > 0 && progress > total) {
        Some(PROGRESS_EXCEEDS_TOTAL)
    } else {
        None
    }
}

pub(crate) fn validate_progress_edit(
    state: &AppState,
    media_id: i64,
    progress: Option<i64>,
    total: Option<i64>,
) -> Result<()> {
    if let Some(error) = progress.and_then(|progress| correction_error(progress, total)) {
        if let Some(account) = account_id(&state.db) {
            if state
                .db
                .pending_change(account, media_id)?
                .is_some_and(|pending| {
                    pending.has_progress_conflict()
                        || pending.error.as_deref() == Some(ENTRY_REPLACED)
                            && pending.excessive_progress(total)
                })
            {
                anyhow::bail!(error);
            }
        }
    }
    Ok(())
}

pub(crate) fn can_recheck_forced_completion(state: &AppState, media_id: i64) -> Result<bool> {
    let Some(account) = account_id(&state.db) else {
        return Ok(false);
    };
    Ok(state
        .db
        .pending_change(account, media_id)?
        .is_some_and(|pending| {
            (!pending.conflict || pending.has_progress_conflict())
                && pending
                    .rejected_progress
                    .as_ref()
                    .is_some_and(anilist::IncompatibleEntryWrite::forced_completion)
        }))
}

fn apply_display_patch(
    state: &AppState,
    pending: &Pending,
    entry: &mut ListEntry,
    current_baseline: bool,
    total: Option<i64>,
) -> Result<()> {
    let mut patch = pending.patch.clone();
    let snapshot = pending.patch.completion_baseline.as_ref().filter(|base| {
        current_baseline && entry.id == Some(base.id) && entry.updated_at == base.updated_at
    });
    patch.apply_completion_total(total);
    if patch.automatic_completion.is_none() {
        patch.reopen_completed(total, pending.base.as_ref());
    }
    if patch.automatic_completion.is_some()
        && Some(entry.progress) == patch.progress
        && (snapshot.is_some()
            || pending.base.as_ref().map_or_else(
                || entry.id.is_none() && entry.queued_creation == patch.creation_key,
                |base| entry.id == base.id && entry.updated_at == base.updated_at,
            ))
    {
        if patch.status.is_none() && Some(&entry.status) == pending.patch.status.as_ref() {
            entry.status = snapshot.map(|base| base.status.clone()).unwrap_or_else(|| {
                pending
                    .base
                    .as_ref()
                    .map_or_else(|| "CURRENT".into(), |base| base.status.clone())
            });
        }
        if patch.repeat.is_none() && Some(entry.repeat) == pending.patch.repeat {
            entry.repeat = snapshot.map_or_else(
                || pending.base.as_ref().map_or(0, |base| base.repeat),
                |base| base.repeat,
            );
        }
    }
    if pending.is_playback() || patch.status.as_deref() == Some("COMPLETED") {
        if let (Some((status, repeat)), Some(base)) =
            (pending.playback_fields(total), pending.playback_baseline())
        {
            patch.status = status;
            patch.repeat = repeat;
            let playback = pending.patch.playback.as_ref();
            // Undo only the old local finale projection. A list sync can supply newer fields.
            if patch.progress.is_some_and(|progress| {
                (entry.progress == progress
                    || (base.progress < entry.progress && entry.progress < progress))
                    && playback.is_none_or(|playback| playback.episode == progress)
            }) && (snapshot.is_some()
                || entry.id == base.id && entry.updated_at == base.updated_at)
            {
                let matches_projected_status = entry.status == "COMPLETED"
                    || playback.is_some_and(|playback| {
                        playback.manual_status
                            && pending.patch.status.as_ref() == Some(&entry.status)
                    });
                if entry.status == "COMPLETED" && patch.status.is_none() {
                    entry
                        .status
                        .clone_from(snapshot.map_or(&base.status, |base| &base.status));
                }
                if matches_projected_status
                    && patch.repeat.is_none()
                    && base.status == "REPEATING"
                    && entry.repeat == base.repeat.saturating_add(1).min(1000)
                {
                    entry.repeat = snapshot.map_or(base.repeat, |base| base.repeat);
                }
            }
        } else if pending.allows_completion_adjustment() {
            (patch.progress, patch.repeat) = pending.completion_values(total);
            let base = snapshot
                .map(|base| (pending.snapshot_progress(base), base.repeat))
                .or_else(|| {
                    if let Some(base) = pending.base.as_ref() {
                        (entry.id == base.id && entry.updated_at == base.updated_at)
                            .then_some((Some(base.progress), base.repeat))
                    } else {
                        (entry.id.is_none() && entry.queued_creation == patch.creation_key)
                            .then_some((Some(0), 0))
                    }
                });
            if let Some((progress, repeat)) = base {
                if let Some(progress) = progress.filter(|_| patch.progress.is_none()) {
                    entry.progress = progress;
                }
                if patch.repeat.is_none()
                    && Some(entry.repeat) == pending.projected_completion_repeat()
                {
                    entry.repeat = repeat;
                }
            }
        }
    }
    // A base snapshot can outlive both the account cache and its score scale.
    if !current_baseline {
        entry.score = None;
    }
    if patch.score.is_some_and(|score| score != 0.0)
        && (pending.score_format.is_none()
            || pending.score_format != state.db.cached_user()?.and_then(|user| user.score_format))
    {
        patch.score = None;
        entry.score = None;
    }
    patch.apply(entry);
    Ok(())
}

pub(crate) fn projected_entry(
    state: &AppState,
    pending: &Pending,
    current: Option<ListEntry>,
) -> Result<ListEntry> {
    let current_baseline = current.is_some();
    let mut entry = current
        .or_else(|| pending.base.clone())
        .unwrap_or(ListEntry {
            media_id: pending.media_id,
            status: "CURRENT".into(),
            ..Default::default()
        });
    let cached = state.db.get_media(pending.media_id)?;
    let total = match &cached {
        Some(media) => Some(media.episodes),
        None => state.db.cached_episode_total(pending.media_id)?,
    };
    apply_display_patch(
        state,
        pending,
        &mut entry,
        current_baseline,
        total.flatten(),
    )?;
    entry.media = cached.or_else(|| pending.saved_media(total));
    if entry.id.is_none() && pending.base.is_none() {
        entry
            .queued_creation
            .clone_from(&pending.patch.creation_key);
    }
    Ok(entry)
}

pub(crate) fn current_entry(state: &AppState, media_id: i64) -> Result<Option<ListEntry>> {
    let stored = state.db.get_entry(media_id)?;
    if let Some(account) = account_id(&state.db) {
        if let Some(pending) = state.db.pending_change(account, media_id)? {
            if overlay_allowed(state, account, &pending, stored.as_ref())?
                && (pending.is_playback()
                    || pending.patch.automatic_completion.is_some()
                    || (stored.is_some() && pending.allows_completion_adjustment()))
                && !pending.deleting
                && !pending.missing_media
            {
                return projected_entry(state, &pending, stored).map(Some);
            }
        }
    }
    Ok(stored)
}

pub(crate) fn overlay_allowed(
    state: &AppState,
    account: i64,
    pending: &Pending,
    stored: Option<&ListEntry>,
) -> Result<bool> {
    if pending.needs_cleanup_only() {
        return Ok(true);
    }
    if pending.conflict && !pending.deleting && !pending.missing_media {
        if !pending.review_target_changed(stored) {
            return Ok(pending.error.as_deref() != Some(ENTRY_REPLACED));
        }
        // An initial conflict with a removed entry may still display the original local edit.
        if pending.error.as_deref() != Some(ENTRY_REPLACED)
            && pending.target_entry_id().is_none()
            && !pending.identity_replaced_by(stored)
        {
            return Ok(true);
        }
    } else if !pending.identity_replaced_by(stored) {
        return Ok(true);
    }
    let origin = state.origin();
    anyhow::ensure!(origin.account_id == Some(account), "Account changed");
    let intent = state
        .auth_intent_guard(origin.generation)
        .map_err(anyhow::Error::msg)?;
    let mut retained = pending.clone();
    retained.mark_entry_replaced(stored);
    state.db.put_pending(account, &retained)?;
    drop(intent);
    entry_changed_from(state, origin, pending.media_id);
    Ok(false)
}

pub(crate) fn cache_entry_replacement(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
    account: i64,
    pending: &Pending,
    entry: Option<&ListEntry>,
) -> Result<bool, String> {
    let replaced = if pending.deleting {
        entry.is_some_and(|entry| entry.id != pending.deletion_id)
    } else if pending.conflict {
        pending.review_target_changed(entry)
    } else {
        pending.identity_replaced_by(entry)
    };
    if !replaced {
        return Ok(false);
    }
    let intent = crate::commands::write_origin_guard(state, origin, token)?;
    let mut retained = pending.clone();
    retained.mark_entry_replaced(entry);
    state
        .db
        .durable_write(|tx| {
            Db::write_pending(tx, account, &retained)?;
            if let Some(entry) = entry {
                Db::write_entry(tx, entry)?;
                anyhow::ensure!(tx.changes() == 1, "the replacement entry was not cached");
            } else {
                Db::delete_entry_from(tx, pending.media_id)?;
            }
            Ok(())
        })
        .map_err(|err| err.to_string())?;
    drop(intent);
    if entry.is_none() {
        state.clear_tracking_prompt_for_media(origin, pending.media_id);
    }
    state.refresh_matchers();
    entry_changed_from(state, origin, pending.media_id);
    Ok(true)
}

#[cfg(test)]
pub(crate) fn local_entry(state: &AppState, pending: &Pending) -> Result<ListEntry> {
    let origin = state.origin();
    let intent = state
        .auth_intent_guard(origin.generation)
        .map_err(anyhow::Error::msg)?;
    let entry = projected_entry(state, pending, state.db.get_entry(pending.media_id)?)?;
    state.db.upsert_entry(&entry)?;
    drop(intent);
    state.refresh_matchers();
    entry_changed_from(state, origin, pending.media_id);
    Ok(entry)
}

pub(crate) fn commit_pending_projection(
    state: &AppState,
    origin: crate::EventOrigin,
    intent: tokio::sync::watch::Ref<'_, u64>,
    account: i64,
    pending: &Pending,
    current: Option<ListEntry>,
) -> Result<ListEntry, String> {
    if pending.error.as_deref() == Some(ENTRY_REPLACED) {
        let entry = current.ok_or(ENTRY_REPLACED)?;
        state
            .db
            .put_pending(account, pending)
            .map_err(|e| e.to_string())?;
        drop(intent);
        entry_changed_from(state, origin, pending.media_id);
        return Ok(entry);
    }
    let entry = projected_entry(state, pending, current).map_err(|e| e.to_string())?;
    state
        .db
        .durable_write(|tx| {
            Db::write_pending(tx, account, pending)?;
            Db::write_entry(tx, &entry)
        })
        .map_err(|e| e.to_string())?;
    drop(intent);
    state.refresh_matchers();
    entry_changed_from(state, origin, pending.media_id);
    Ok(entry)
}

pub(crate) fn overlay(state: &AppState) -> Result<std::collections::HashMap<i64, crate::Media>> {
    let mut saved_media = std::collections::HashMap::new();
    if let Some(account) = account_id(&state.db) {
        let pending = state.db.pending(account)?;
        let mut matchers_changed = false;
        let result = pending.into_iter().try_for_each(|pending| -> Result<()> {
            if pending.needs_cleanup_only() {
                return Ok(());
            }
            let stored = state.db.get_entry(pending.media_id)?;
            if !overlay_allowed(state, account, &pending, stored.as_ref())? {
                return Ok(());
            }
            if pending.deleting {
                if let Some(media) =
                    pending.saved_media(state.db.cached_episode_total(pending.media_id)?)
                {
                    saved_media.insert(pending.media_id, media);
                }
                return Ok(());
            }
            if pending.missing_media {
                if stored.is_some() {
                    state.db.delete_entry(pending.media_id)?;
                    matchers_changed = true;
                }
                return Ok(());
            }
            let mut entry = projected_entry(state, &pending, stored.clone())?;
            if stored.as_ref().is_none_or(|row| row.media.is_none()) {
                if let Some(media) = entry.media.take() {
                    saved_media.insert(entry.media_id, media);
                }
            }
            if stored.as_ref().is_some_and(|stored| {
                stored.status == entry.status
                    && stored.progress == entry.progress
                    && stored.score == entry.score
                    && stored.repeat == entry.repeat
                    && stored.queued_creation == entry.queued_creation
            }) {
                return Ok(());
            }
            state.db.upsert_entry(&entry)?;
            matchers_changed |= stored
                .as_ref()
                .is_none_or(|stored| stored.status != entry.status);
            Ok(())
        });
        if matchers_changed {
            state.refresh_matchers();
        }
        result?;
    }
    Ok(saved_media)
}

pub(crate) fn mark_media_missing_from(
    state: &AppState,
    origin: crate::EventOrigin,
    intent: tokio::sync::watch::Ref<'_, u64>,
    media_id: i64,
    remove_media: bool,
) -> Result<()> {
    let pending = match origin.account_id {
        Some(account) => state
            .db
            .pending_change(account, media_id)?
            .map(|p| (account, p)),
        None => None,
    };
    commit_missing_media(state, origin, intent, media_id, pending, remove_media)
}

pub(crate) fn commit_missing_media(
    state: &AppState,
    origin: crate::EventOrigin,
    intent: tokio::sync::watch::Ref<'_, u64>,
    media_id: i64,
    pending: Option<(i64, Pending)>,
    remove_media: bool,
) -> Result<()> {
    let pending = pending
        .filter(|(_, pending)| !pending.needs_cleanup_only())
        .map(|(account, mut pending)| {
            pending.mark_media_missing();
            (account, pending)
        });
    if pending.is_none() && !remove_media {
        return Ok(());
    }
    if let Err(removal_err) =
        state
            .db
            .commit_media_removal(remove_media.then_some(media_id), |tx| {
                if let Some((account, pending)) = &pending {
                    Db::write_pending(tx, *account, pending)?;
                }
                tx.execute("DELETE FROM list_entry WHERE media_id = ?", [media_id])?;
                Ok(())
            })
    {
        if !remove_media {
            if let Some((account, pending)) = &pending {
                let fallback_err = state.db.put_pending(*account, pending).err();
                drop(intent);
                state.clear_tracking_prompt_for_media(origin, media_id);
                state.refresh_matchers();
                entry_changed_from(state, origin, media_id);
                if let Some(conflict_err) = fallback_err {
                    return Err(anyhow::anyhow!(
                        "{removal_err}; failed to mark pending change missing: {conflict_err}"
                    ));
                }
            }
        }
        return Err(removal_err);
    }
    drop(intent);
    state.clear_tracking_prompt_for_media(origin, media_id);
    state.refresh_matchers();
    entry_changed_from(state, origin, media_id);
    Ok(())
}

pub(crate) fn remote_entry(media_id: i64, remote: anilist::SavedEntry) -> ListEntry {
    ListEntry {
        id: Some(remote.id),
        media_id,
        status: remote.status,
        progress: remote.progress,
        score: remote.score,
        repeat: remote.repeat,
        updated_at: remote.updated_at,
        ..Default::default()
    }
}

fn entry_changed_from(state: &AppState, origin: crate::EventOrigin, media_id: i64) {
    state.emit_from(
        origin,
        crate::EventKind::PendingChanged(Some(vec![media_id])),
    );
}

pub(crate) fn publish_from(state: &AppState, origin: crate::EventOrigin, entry: &ListEntry) {
    state.emit_from(origin, crate::EventKind::EpisodeUpdated(entry.clone()));
}

pub(crate) fn conflict_in_format(
    pending: &Pending,
    remote: Option<&ListEntry>,
    score_format: Option<&str>,
) -> bool {
    conflict_at_progress(pending, remote, pending.patch.progress, None, score_format)
}

fn conflict_at_progress(
    pending: &Pending,
    remote: Option<&ListEntry>,
    progress: Option<i64>,
    remote_total: Option<i64>,
    score_format: Option<&str>,
) -> bool {
    let rejected = pending.progress_write_rejection();
    let Some(remote) = remote else {
        return pending.base.is_some() || rejected.is_some();
    };
    if rejected.is_some_and(|rejected| !rejected.matches_entry(remote)) {
        return true;
    }
    let p = &pending.patch;
    if let Some(base) = &pending.base {
        let status_changed = (p.status.is_some() || progress.is_some())
            && remote.status != base.status
            && p.status.as_ref() != Some(&remote.status);
        let progress_changed = progress.is_some_and(|v| {
            remote.progress != base.progress
                && remote.progress != v
                && p.progress != Some(remote.progress)
        });
        let explains_status = rejected.is_some_and(|rejected| {
            rejected.requested_status.is_some()
                || (rejected.clamped_active_entry(base)
                    && remote_total.is_none_or(|total| total == rejected.progress))
        });
        if base.id != remote.id
            || (status_changed && !explains_status)
            || (progress_changed && rejected.is_none())
        {
            return true;
        }
    } else if rejected.is_none() {
        return true;
    }
    let base_repeat = pending.base.as_ref().map(|base| base.repeat);
    p.score.is_some_and(|v| {
        remote.score != Some(v)
            && comparable_base_score(pending, score_format)
                .is_none_or(|score| remote.score != Some(score))
    }) || ((p.repeat.is_some() || progress.is_some() && base_repeat.is_some())
        && base_repeat != Some(remote.repeat)
        && p.repeat != Some(remote.repeat))
}

pub(crate) fn already_applied(pending: &Pending, remote: &ListEntry) -> bool {
    already_applied_at_progress(pending, remote, pending.patch.progress)
}

fn already_applied_at_progress(
    pending: &Pending,
    remote: &ListEntry,
    progress: Option<i64>,
) -> bool {
    // A local creation key and matching fields do not identify an AniList entry.
    if pending.identity_replaced_by(Some(remote)) {
        return false;
    }
    if pending.base.as_ref().is_some_and(|base| {
        base.id != remote.id
            || (progress.is_some() && remote.repeat != pending.patch.repeat.unwrap_or(base.repeat))
    }) {
        return false;
    }
    let p = &pending.patch;
    p.status.as_ref().is_none_or(|v| remote.status == *v)
        && progress.is_none_or(|v| remote.progress == v)
        && p.score.is_none_or(|v| remote.score == Some(v))
        && p.repeat.is_none_or(|v| remote.repeat == v)
}

#[cfg(test)]
pub(crate) async fn flush_unlocked(state: &AppState) -> Result<(), String> {
    flush_from(state, state.origin())
        .await
        .map_err(String::from)
}

/// Caller holds remote_lock. A saved account ID only identifies the local queue owner.
pub(crate) async fn confirm_write_account(
    state: &AppState,
    origin: crate::EventOrigin,
    al: &anilist::AniList,
    account: i64,
) -> Result<(), String> {
    let token = al.token();
    match verify_write_account(state, origin, al, account).await {
        Ok(()) => Ok(()),
        Err(e) => {
            let _entry = state.entry_lock.lock().await;
            crate::commands::check_write_origin(state, origin, &token)?;
            Err(crate::commands::write_err(state, origin, &token, &e))
        }
    }
}

pub(crate) async fn verify_write_account(
    state: &AppState,
    origin: crate::EventOrigin,
    al: &anilist::AniList,
    account: i64,
) -> Result<()> {
    let token = al.token();
    crate::commands::check_write_origin(state, origin, &token).map_err(anyhow::Error::msg)?;
    if origin.account_id.is_some_and(|owner| owner != account) {
        anyhow::bail!("Account changed");
    }
    if state.anilist.lock().verified_account() == Some(account) {
        return Ok(());
    }
    if origin.account_id.is_none() {
        anyhow::bail!("Account changed");
    }
    let result = al.viewer().await;
    let _entry = state.entry_lock.lock().await;
    let _intent =
        crate::commands::write_origin_guard(state, origin, &token).map_err(anyhow::Error::msg)?;
    let user = match result {
        Err(e) if anilist::media_not_found(&e) => {
            anyhow::bail!("AniList could not verify the saved account: {e}")
        }
        result => result?,
    };
    state.anilist.lock().record_viewer(user.id);
    if user.id != account {
        anyhow::bail!("Account changed");
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) enum EntryFlushError {
    Entry(String),
    Batch(String),
}

impl EntryFlushError {
    pub(crate) fn from_remote(error: &anyhow::Error, message: String) -> Self {
        if anilist::is_entry_retry_error(error) {
            Self::Entry(message)
        } else {
            Self::Batch(message)
        }
    }

    fn record(self, first_error: &mut Option<Self>) -> Result<(), Self> {
        match self {
            Self::Entry(_) => {
                first_error.get_or_insert(self);
                Ok(())
            }
            Self::Batch(_) => Err(self),
        }
    }
}

impl From<String> for EntryFlushError {
    fn from(message: String) -> Self {
        Self::Batch(message)
    }
}

impl From<EntryFlushError> for String {
    fn from(error: EntryFlushError) -> Self {
        match error {
            EntryFlushError::Entry(message) | EntryFlushError::Batch(message) => message,
        }
    }
}

fn retry_cursor_key(account: i64) -> String {
    format!("pending_retry_cursor:{account}")
}

fn retry_after(db: &Db, account: i64) -> Result<Option<i64>, EntryFlushError> {
    Ok(db
        .get_setting(&retry_cursor_key(account))
        .map_err(|error| error.to_string())?
        .and_then(|value| value.parse().ok()))
}

/// Caller holds remote_lock so queued writes and account replacement remain ordered.
pub(crate) async fn flush_from(
    state: &AppState,
    origin: crate::EventOrigin,
) -> Result<(), EntryFlushError> {
    let _guard = state.entry_lock.lock().await;
    if !state.origin_is_current(origin) {
        return Err(EntryFlushError::Batch("Account changed".into()));
    }
    let Some(account) = origin.account_id else {
        return Ok(());
    };
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    if !al.has_token() {
        return Ok(());
    }
    let mut pending = state
        .db
        .pending(account)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|p| !p.conflict)
        .collect::<Vec<_>>();
    if let Some(after) = retry_after(&state.db, account)? {
        let split = pending.partition_point(|pending| pending.media_id <= after);
        pending.rotate_left(split);
    }
    pending.truncate(10);
    drop(_guard);
    if pending.iter().any(|pending| !pending.needs_cleanup_only()) {
        confirm_write_account(state, origin, &al, account).await?;
    }
    let mut first_error = None;
    for pending in pending {
        if let Err(error) = flush_one_unlocked(state, origin, &al, account, pending).await {
            error.record(&mut first_error)?;
        }
    }
    first_error.map_or(Ok(()), Err)
}

pub(crate) async fn flush_background(state: &AppState) -> Result<(), String> {
    let origin = state.origin();
    let (account, token, media_ids) = {
        let _remote = state.remote_lock.lock().await;
        let _guard = state.entry_lock.lock().await;
        if !state.origin_is_current(origin) {
            return Ok(());
        }
        let Some(account) = account_id(&state.db) else {
            return Ok(());
        };
        let token = state.anilist.lock().token();
        if token.is_none() {
            return Ok(());
        }
        let media_ids = state
            .db
            .pending_background_ids(account, retry_after(&state.db, account)?)
            .map_err(|e| e.to_string())?;
        (account, token, media_ids)
    };
    let mut first_error = None;
    for media_id in media_ids {
        // Tokio's FIFO mutex admits waiting edits between complete remote writes.
        let _remote = state.remote_lock.lock().await;
        let _guard = state.entry_lock.lock().await;
        let al = state
            .anilist
            .lock()
            .for_intent(&state.auth_intent, origin.generation);
        if account_id(&state.db) != Some(account)
            || al.token() != token
            || !state.origin_is_current(origin)
        {
            return Ok(());
        }
        let pending = state
            .db
            .pending_change(account, media_id)
            .map_err(|e| e.to_string())?
            .filter(|pending| !pending.conflict);
        drop(_guard);
        if let Some(pending) = pending {
            if !pending.needs_cleanup_only() {
                confirm_write_account(state, origin, &al, account).await?;
            }
            if let Err(error) = flush_one_unlocked(state, origin, &al, account, pending).await {
                error.record(&mut first_error)?;
            }
        }
    }
    first_error.map_or(Ok(()), |error| Err(error.into()))
}

/// Caller holds remote_lock through preflight, mutation and local acknowledgement.
async fn flush_one_unlocked(
    state: &AppState,
    origin: crate::EventOrigin,
    al: &anilist::AniList,
    account: i64,
    mut pending: Pending,
) -> Result<(), EntryFlushError> {
    let token = al.token();
    crate::commands::check_write_origin(state, origin, &token)?;
    if pending.needs_cleanup_only() {
        let _guard = state.entry_lock.lock().await;
        remove_acknowledged_pending(state, origin, &token, account, pending.media_id)?;
        return Ok(());
    }
    if pending.deleting {
        return crate::commands::delete_entry_unlocked(&pending, false, state, origin).await;
    }
    {
        let _guard = state.entry_lock.lock().await;
        let stored = state
            .db
            .get_entry(pending.media_id)
            .map_err(|e| e.to_string())?;
        if !overlay_allowed(state, account, &pending, stored.as_ref()).map_err(|e| e.to_string())? {
            return Ok(());
        }
    }
    check_pending_score_format(state, origin, al, account, &mut pending).await?;
    let query_format = state.cached_score_format()?;
    let result = al
        .entry_by_media_id_with_episodes(pending.media_id, query_format.as_deref())
        .await;
    let _guard = state.entry_lock.lock().await;
    crate::commands::check_write_origin(state, origin, &token)?;
    let (remote, reported_episodes) = match result {
        Ok((remote, episodes)) => {
            cache_reported_episodes(state, origin, &token, pending.media_id, episodes)?;
            (remote.map(|e| remote_entry(pending.media_id, e)), episodes)
        }
        Err(e) if anilist::media_not_found(&e) => {
            let intent = crate::commands::write_origin_guard(state, origin, &token)?;
            mark_media_missing_from(state, origin, intent, pending.media_id, false)
                .map_err(|e| e.to_string())?;
            return Err(e.to_string().into());
        }
        Err(e) => {
            let conflict = !anilist::is_retryable(&e) && !anilist::is_auth_rejection(&e);
            let entry_retry_error = anilist::is_entry_retry_error(&e);
            let (pending_changed, write_error) =
                crate::commands::settle_write_error(state, origin, &token, &e, |message| {
                    let Some(mut current) = state
                        .db
                        .pending_change(account, pending.media_id)
                        .map_err(|e| e.to_string())?
                    else {
                        return Ok(false);
                    };
                    let next_conflict = current.conflict || conflict;
                    if current.error.as_deref() == Some(message)
                        && current.conflict == next_conflict
                    {
                        if entry_retry_error {
                            state
                                .db
                                .durable_write(|tx| {
                                    Db::write_retry_position(tx, account, pending.media_id)
                                })
                                .map_err(|e| e.to_string())?;
                        }
                        return Ok(false);
                    }
                    current.error = Some(message.into());
                    current.conflict = next_conflict;
                    state
                        .db
                        .put_pending_with_retry_position(account, &current, entry_retry_error)
                        .map_err(|e| e.to_string())?;
                    Ok(true)
                })?;
            if pending_changed && !anilist::is_auth_rejection(&e) {
                entry_changed_from(state, origin, pending.media_id);
            }
            return Err(EntryFlushError::from_remote(&e, write_error));
        }
    };
    drop(_guard);
    // Equal numbers on different scales cannot acknowledge a saved score.
    check_pending_score_format(state, origin, al, account, &mut pending).await?;
    let _guard = state.entry_lock.lock().await;
    crate::commands::check_write_origin(state, origin, &token)?;
    if cache_entry_replacement(state, origin, &token, account, &pending, remote.as_ref())? {
        return Ok(());
    }
    let remote_episodes = reported_episodes.flatten();
    let total = pending.replay_total(&state.db, reported_episodes)?;
    if (total.is_none() || pending.patch.legacy_completion_review)
        && pending.has_unverified_completion_values()
    {
        let intent = crate::commands::write_origin_guard(state, origin, &token)?;
        pending.patch.legacy_completion_review = true;
        pending.record_conflict(LEGACY_COMPLETION_UNKNOWN.into());
        state
            .db
            .put_pending(account, &pending)
            .map_err(|e| e.to_string())?;
        drop(intent);
        entry_changed_from(state, origin, pending.media_id);
        return Ok(());
    }
    if !reconcile_queued_playback(
        state,
        origin,
        &token,
        account,
        &mut pending,
        remote_episodes,
    )? {
        return Ok(());
    }
    let baseline = pending.progress_write_rejection().and_then(|rejected| {
        remote
            .as_ref()
            .filter(|entry| rejected.matches_entry(entry))
    });
    let replay = pending.replay_at_total(baseline, remote_episodes, total);
    if pending.patch.automatic_completion.is_none() {
        pending.patch.status.clone_from(&replay.patch.status);
    }
    let progress = replay.progress_for_total(total);
    let overshoot = pending.overshoot_total(progress, remote_episodes, total);
    if let Some(entry) = remote.as_ref().filter(|entry| {
        overshoot.is_none()
            && pending
                .progress_write_rejection()
                .is_none_or(|rejected| rejected.matches_entry(entry))
            && already_applied_at_progress(&replay, entry, progress)
    }) {
        return acknowledge_remote_entry(state, origin, &token, account, entry.clone())
            .map_err(Into::into);
    }
    if conflict_at_progress(
        &replay,
        remote.as_ref(),
        progress,
        remote_episodes,
        query_format.as_deref(),
    ) {
        let intent = crate::commands::write_origin_guard(state, origin, &token)?;
        pending.conflict = true;
        pending.patch.review_target = Some(ReviewTarget {
            entry_id: remote.as_ref().and_then(|entry| entry.id),
        });
        pending.error = Some(
            "AniList changed while this update was waiting. Choose which version to keep.".into(),
        );
        state
            .db
            .put_pending(account, &pending)
            .map_err(|e| e.to_string())?;
        drop(intent);
        entry_changed_from(state, origin, pending.media_id);
        return Ok(());
    }
    drop(_guard);
    send_pending(
        state,
        origin,
        al,
        account,
        pending,
        remote,
        reported_episodes,
        true,
        None,
    )
    .await
    .map(drop)
}

pub(crate) fn cache_reported_episodes(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
    media_id: i64,
    episodes: anilist::ReportedEpisodes,
) -> Result<(), String> {
    if let Some(total) = episodes {
        let intent = crate::commands::write_origin_guard(state, origin, token)?;
        if state
            .db
            .cache_episode_total(media_id, total)
            .map_err(|e| e.to_string())?
        {
            drop(intent);
            state.refresh_matchers();
        }
    }
    Ok(())
}

pub(crate) async fn prepare_score_confirmation(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
    media_id: i64,
    score: Option<f64>,
    result: &Result<(anilist::SavedEntry, Option<i64>)>,
) -> Result<bool, String> {
    if !score.is_some_and(|score| score != 0.0) {
        return Ok(false);
    }
    let total = match result {
        Ok((_, total)) => total.map(Some),
        Err(error) => match error.downcast_ref::<anilist::IncompatibleEntryWrite>() {
            Some(rejected) if rejected.score_or_repeat_only => rejected.total,
            _ => return Ok(false),
        },
    };
    // A later Viewer failure cannot invalidate a confirmed episode total.
    if let Some(total) = total {
        let _entry = state.entry_lock.lock().await;
        match crate::commands::write_origin_guard(state, origin, token) {
            Ok(intent) => {
                // Downstream settlement retries the cache write and persists conflicts.
                if let Ok(true) = state.db.cache_episode_total(media_id, total) {
                    drop(intent);
                    state.refresh_matchers();
                }
            }
            Err(error) => {
                if result.is_ok() {
                    return Err(error);
                }
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn remove_acknowledged_pending(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
    account: i64,
    media_id: i64,
) -> Result<(), String> {
    let intent = crate::commands::write_origin_guard(state, origin, token)?;
    state
        .db
        .remove_pending(account, media_id)
        .map_err(|e| e.to_string())?;
    drop(intent);
    entry_changed_from(state, origin, media_id);
    Ok(())
}

fn acknowledge_remote_entry(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
    account: i64,
    mut entry: ListEntry,
) -> Result<(), String> {
    let intent = crate::commands::write_origin_guard(state, origin, token)?;
    state
        .db
        .cache_acknowledged_entry(Some(account), &mut entry, None)
        .map_err(|e| e.to_string())?;
    entry.media = state
        .db
        .get_media(entry.media_id)
        .map_err(|e| e.to_string())?;
    let acknowledgement = state.db.remove_pending(account, entry.media_id);
    drop(intent);
    state.refresh_matchers();
    publish_from(state, origin, &entry);
    entry_changed_from(state, origin, entry.media_id);
    acknowledgement.map_err(|e| e.to_string())
}

fn acknowledge_confirmed_entry(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
    account: i64,
    mut entry: ListEntry,
    confirmed_total: Option<i64>,
) -> Result<(), String> {
    let origin_result = crate::commands::write_origin_guard(state, origin, token);
    if let Err(origin_error) = &origin_result {
        // Settle a confirmed write before a waiting auth change takes remote_lock.
        if !crate::commands::write_session_account_matches(state, origin, token) {
            if let Err(error) = state.db.remove_pending(account, entry.media_id) {
                state
                    .db
                    .mark_acknowledged_pending(account, &entry)
                    .map_err(|e| e.to_string())?;
                return Err(error.to_string());
            }
            return Err(origin_error.clone());
        }
    }
    state
        .db
        .cache_acknowledged_entry(Some(account), &mut entry, confirmed_total)
        .map_err(|e| e.to_string())?;
    entry.media = state
        .db
        .get_media(entry.media_id)
        .map_err(|e| e.to_string())?;
    let acknowledgement = state.db.remove_pending(account, entry.media_id);
    match origin_result {
        Ok(intent) => {
            drop(intent);
            state.refresh_matchers();
            publish_from(state, origin, &entry);
            entry_changed_from(state, origin, entry.media_id);
            acknowledgement.map_err(|e| e.to_string())
        }
        Err(origin_error) => {
            state.refresh_matchers();
            acknowledgement.map_err(|e| e.to_string())?;
            Err(origin_error)
        }
    }
}

fn keep_anilist_entry(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
    account: i64,
    media_id: i64,
    mut entry: Option<ListEntry>,
    reported_total: anilist::ReportedEpisodes,
) -> Result<(), String> {
    let intent = crate::commands::write_origin_guard(state, origin, token)?;
    if let Some(entry) = &mut entry {
        entry.media = state.db.get_media(media_id).map_err(|e| e.to_string())?;
        if let (Some(media), Some(total)) = (&mut entry.media, reported_total) {
            media.episodes = total;
        }
    }
    state
        .db
        .restore_and_remove_pending(account, media_id, entry.as_ref(), reported_total)
        .map_err(|e| e.to_string())?;
    drop(intent);
    if entry.is_none() {
        state.clear_tracking_prompt_for_media(origin, media_id);
    }
    state.refresh_matchers();
    if let Some(entry) = &entry {
        publish_from(state, origin, entry);
    }
    entry_changed_from(state, origin, media_id);
    Ok(())
}

pub(crate) struct ScoreFormatError {
    pub message: String,
    pub format_mismatch: bool,
    pub retryable: bool,
    pub auth_rejected: bool,
    pub account_changed: bool,
}

async fn check_pending_score_format(
    state: &AppState,
    origin: crate::EventOrigin,
    al: &anilist::AniList,
    account: i64,
    pending: &mut Pending,
) -> Result<(), String> {
    if let Err(error) = check_score_format_detailed(state, origin, al, account, pending, true).await
    {
        if error.auth_rejected || error.account_changed {
            return Err(error.message);
        }
        let _guard = state.entry_lock.lock().await;
        let intent = crate::commands::write_origin_guard(state, origin, &al.token())?;
        if error.format_mismatch || !error.retryable && !pending.conflict {
            pending.record_conflict(error.message.clone());
        } else {
            pending.record_retry_error(&error.message);
        }
        state
            .db
            .put_pending(account, pending)
            .map_err(|e| e.to_string())?;
        drop(intent);
        entry_changed_from(state, origin, pending.media_id);
        return Err(error.message);
    }
    Ok(())
}

async fn confirm_pending_score_format(
    state: &AppState,
    origin: crate::EventOrigin,
    al: &anilist::AniList,
    account: i64,
    pending: &mut Pending,
    rejected: Option<&anilist::IncompatibleEntryWrite>,
    remote_episodes: Option<i64>,
) -> Result<(), String> {
    let Some(rejected) = rejected else {
        return check_pending_score_format(state, origin, al, account, pending).await;
    };
    let mut refused = pending.clone();
    refused.record_incompatible_write(rejected.clone(), remote_episodes);
    if let Err(error) =
        check_score_format_detailed(state, origin, al, account, &refused, true).await
    {
        if error.auth_rejected {
            return Err(error.message);
        }
        let _guard = state.entry_lock.lock().await;
        if error.account_changed {
            let intent = crate::commands::write_origin_guard(state, origin, &al.token()).ok();
            state
                .db
                .put_pending(account, &refused)
                .map_err(|e| e.to_string())?;
            if let Some(intent) = intent {
                drop(intent);
                entry_changed_from(state, origin, pending.media_id);
            }
            return Err(error.message);
        }
        let intent = match crate::commands::write_origin_guard(state, origin, &al.token()) {
            Ok(intent) => intent,
            Err(origin_error) => {
                if error.format_mismatch {
                    refused.record_conflict(error.message);
                }
                state
                    .db
                    .put_pending(account, &refused)
                    .map_err(|e| e.to_string())?;
                return Err(origin_error);
            }
        };
        if error.format_mismatch {
            refused.record_conflict(error.message.clone());
        } else {
            refused.record_retry_error(&error.message);
        }
        *pending = refused;
        state
            .db
            .put_pending(account, pending)
            .map_err(|e| e.to_string())?;
        drop(intent);
        entry_changed_from(state, origin, pending.media_id);
        return Err(error.message);
    }
    Ok(())
}

pub(crate) async fn check_score_format_detailed(
    state: &AppState,
    origin: crate::EventOrigin,
    al: &anilist::AniList,
    account: i64,
    pending: &Pending,
    persist_on_auth_rejection: bool,
) -> Result<(), ScoreFormatError> {
    let replaced = |message| ScoreFormatError {
        message,
        format_mismatch: false,
        retryable: false,
        auth_rejected: false,
        account_changed: true,
    };
    let token = al.token();
    crate::commands::check_write_origin(state, origin, &token).map_err(replaced)?;
    if pending.patch.score.is_none_or(|score| score == 0.0) {
        return Ok(());
    }
    let format = pending.score_format.as_deref();
    if !known_score_format(format) {
        return Err(ScoreFormatError {
            message: SCORE_FORMAT_ERROR.into(),
            format_mismatch: true,
            retryable: false,
            auth_rejected: false,
            account_changed: false,
        });
    }
    let result = al.viewer().await;
    let _guard = state.entry_lock.lock().await;
    crate::commands::check_write_origin(state, origin, &token).map_err(replaced)?;
    let user = result.map_err(|e| {
        let auth_rejected = anilist::is_auth_rejection(&e);
        let message = if auth_rejected {
            match crate::commands::settle_write_error(state, origin, &token, &e, |message| {
                if persist_on_auth_rejection {
                    let mut retained = pending.clone();
                    retained.record_retry_error(message);
                    state
                        .db
                        .put_pending(account, &retained)
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            }) {
                Ok(((), message)) => message,
                Err(message) => return replaced(message),
            }
        } else {
            e.to_string()
        };
        ScoreFormatError {
            retryable: anilist::is_retryable(&e),
            auth_rejected,
            message,
            format_mismatch: false,
            account_changed: false,
        }
    })?;
    let _intent = crate::commands::write_origin_guard(state, origin, &token).map_err(replaced)?;
    state.anilist.lock().record_viewer(user.id);
    if user.id != account {
        return Err(ScoreFormatError {
            message: "Account changed".into(),
            format_mismatch: false,
            retryable: false,
            auth_rejected: false,
            account_changed: true,
        });
    }
    let matches = user.score_format.as_deref() == format;
    state
        .db
        .replace_account(token.as_deref().expect("validated session token"), &user)
        .map_err(|e| ScoreFormatError {
            message: e.to_string(),
            format_mismatch: false,
            retryable: false,
            auth_rejected: false,
            account_changed: false,
        })?;
    *state.user.lock() = Some(user);
    if !matches {
        return Err(ScoreFormatError {
            message: SCORE_FORMAT_ERROR.into(),
            format_mismatch: true,
            retryable: false,
            auth_rejected: false,
            account_changed: false,
        });
    }
    Ok(())
}

fn reconcile_queued_playback(
    state: &AppState,
    origin: crate::EventOrigin,
    token: &Option<String>,
    account: i64,
    pending: &mut Pending,
    remote_total: Option<i64>,
) -> Result<bool, String> {
    if !pending.is_playback() {
        return Ok(true);
    }
    let intent = crate::commands::write_origin_guard(state, origin, token)?;
    let previous = (pending.patch.status.clone(), pending.patch.repeat);
    let in_range = pending.refresh_playback_total(state, remote_total)?;
    let conflict_changed = if !in_range {
        let total = remote_total.or(state
            .db
            .episode_total(pending.media_id)
            .map_err(|e| e.to_string())?);
        pending.record_progress_conflict(crate::commands::EPISODE_EXCEEDS_TOTAL, total)
    } else {
        false
    };
    let pending_changed =
        conflict_changed || previous != (pending.patch.status.clone(), pending.patch.repeat);
    let stored = state
        .db
        .get_entry(pending.media_id)
        .map_err(|e| e.to_string())?;
    let entry = projected_entry(state, pending, stored.clone()).map_err(|e| e.to_string())?;
    let entry_changed = pending.error.as_deref() != Some(ENTRY_REPLACED)
        && !pending.identity_replaced_by(stored.as_ref())
        && stored.as_ref().is_none_or(|stored| {
            stored.status != entry.status
                || stored.progress != entry.progress
                || stored.repeat != entry.repeat
                || stored.score != entry.score
        });
    if pending_changed && entry_changed {
        state
            .db
            .durable_write(|tx| {
                Db::write_pending(tx, account, pending)?;
                Db::write_entry(tx, &entry)
            })
            .map_err(|e| e.to_string())?;
    } else if pending_changed {
        state
            .db
            .put_pending(account, pending)
            .map_err(|e| e.to_string())?;
    } else if entry_changed {
        state.db.upsert_entry(&entry).map_err(|e| e.to_string())?;
    }
    drop(intent);
    if entry_changed {
        state.refresh_matchers();
        publish_from(state, origin, &entry);
    }
    if pending_changed || entry_changed {
        entry_changed_from(state, origin, pending.media_id);
    }
    Ok(in_range)
}

#[allow(clippy::too_many_arguments)]
async fn send_pending(
    state: &AppState,
    origin: crate::EventOrigin,
    al: &anilist::AniList,
    account: i64,
    mut pending: Pending,
    remote: Option<ListEntry>,
    reported_episodes: anilist::ReportedEpisodes,
    advance_retry_position: bool,
    displayed: Option<&PendingChange>,
) -> Result<Option<String>, EntryFlushError> {
    if pending.missing_media {
        return Err(EntryFlushError::Batch(
            "AniList no longer has this anime. Its saved change can be discarded.".into(),
        ));
    }
    let remote_episodes = reported_episodes.flatten();
    let total = pending.replay_total(&state.db, reported_episodes)?;
    let replay = pending.replay_at_total(remote.as_ref(), remote_episodes, total);
    if pending.patch.automatic_completion.is_none() {
        pending.patch.status.clone_from(&replay.patch.status);
    }
    let progress = replay.progress_for_total(total);
    if let Some(displayed) = displayed {
        displayed.check_patch(progress, &replay.patch)?;
    }
    let token = al.token();
    let overshoot = pending.overshoot_total(progress, remote_episodes, total);
    let rejection = overshoot
        .map(|_| PROGRESS_EXCEEDS_TOTAL)
        .or_else(|| replay.progress_rejection(remote.as_ref(), remote_episodes, progress));
    if let Some(error) = rejection {
        let _guard = state.entry_lock.lock().await;
        let intent = crate::commands::write_origin_guard(state, origin, &token)?;
        if pending.record_progress_conflict(error, overshoot) {
            state
                .db
                .put_pending(account, &pending)
                .map_err(|e| e.to_string())?;
            drop(intent);
            entry_changed_from(state, origin, pending.media_id);
        }
        return Ok(Some(error.into()));
    }
    let entry_id = remote.and_then(|entry| entry.id);
    let p = &replay.patch;
    let status = p
        .status
        .as_deref()
        .map(crate::commands::parse_status)
        .transpose()?;
    let score_format = state.cached_score_format()?;
    if displayed.is_some()
        && p.score.is_some_and(|score| score != 0.0)
        && score_format != pending.score_format
    {
        return Err(EntryFlushError::Batch(PENDING_CHANGED.into()));
    }
    crate::commands::check_write_origin(state, origin, &token)?;
    let saved = al
        .save_entry(
            pending.media_id,
            entry_id,
            status,
            progress,
            p.score,
            p.repeat,
            score_format.as_deref(),
            replay.allows_completion_adjustment(),
        )
        .await;
    if prepare_score_confirmation(state, origin, &token, pending.media_id, p.score, &saved).await? {
        let rejected = saved
            .as_ref()
            .err()
            .and_then(|e| e.downcast_ref::<anilist::IncompatibleEntryWrite>());
        confirm_pending_score_format(
            state,
            origin,
            al,
            account,
            &mut pending,
            rejected,
            remote_episodes,
        )
        .await?;
    }
    let _guard = state.entry_lock.lock().await;
    match saved {
        Ok((saved, confirmed_total)) => {
            let mut entry = remote_entry(pending.media_id, saved);
            // Only this creation's mutation can confirm its new identity.
            if entry_id.is_none() && pending.base.is_none() {
                entry.queued_creation = pending.patch.creation_key;
            }
            acknowledge_confirmed_entry(state, origin, &token, account, entry, confirmed_total)?;
            Ok(None)
        }
        Err(e)
            if !anilist::is_retryable(&e)
                && !anilist::is_auth_rejection(&e)
                && !e.is::<anilist::UnsentRequest>() =>
        {
            // Settle this account's dispatched mutation before a waiting login takes remote_lock.
            let rejected = e.downcast_ref::<anilist::IncompatibleEntryWrite>();
            let missing = anilist::media_not_found(&e);
            if let Some(rejected) = rejected {
                pending.record_incompatible_write(rejected.clone(), remote_episodes);
            } else if missing && entry_id.is_none() {
                match crate::commands::write_origin_guard(state, origin, &token) {
                    Ok(intent) => {
                        let media_id = pending.media_id;
                        commit_missing_media(
                            state,
                            origin,
                            intent,
                            media_id,
                            Some((account, pending)),
                            false,
                        )
                        .map_err(|e| e.to_string())?;
                        return Err(e.to_string().into());
                    }
                    Err(error) => {
                        pending.mark_media_missing();
                        state
                            .db
                            .put_pending(account, &pending)
                            .map_err(|e| e.to_string())?;
                        return Err(error.into());
                    }
                }
            } else {
                pending.record_conflict(if missing {
                    "Your AniList entry changed or was removed during sync. Choose which version to keep.".into()
                } else {
                    e.to_string()
                });
            }
            state
                .db
                .put_pending(account, &pending)
                .map_err(|e| e.to_string())?;
            crate::commands::check_write_origin(state, origin, &token)?;
            if let Some(rejected) = rejected {
                let cache_result = cache_reported_episodes(
                    state,
                    origin,
                    &token,
                    pending.media_id,
                    rejected.total,
                );
                entry_changed_from(state, origin, pending.media_id);
                cache_result?;
                return Ok(Some(e.to_string()));
            }
            entry_changed_from(state, origin, pending.media_id);
            Err(e.to_string().into())
        }
        Err(e) => {
            let ((), write_error) =
                crate::commands::settle_write_error(state, origin, &token, &e, |message| {
                    pending.record_retry_error(message);
                    state
                        .db
                        .put_pending_with_retry_position(
                            account,
                            &pending,
                            advance_retry_position && anilist::is_entry_retry_error(&e),
                        )
                        .map_err(|e| e.to_string())
                })?;
            if !anilist::is_auth_rejection(&e) {
                let cache_result = e
                    .downcast_ref::<anilist::UnconfirmedEntryWrite>()
                    .map(|unconfirmed| {
                        cache_reported_episodes(
                            state,
                            origin,
                            &token,
                            pending.media_id,
                            unconfirmed.0,
                        )
                    })
                    .transpose();
                entry_changed_from(state, origin, pending.media_id);
                cache_result?;
            }
            Err(EntryFlushError::from_remote(&e, write_error))
        }
    }
}

pub async fn get_pending_changes(state: &AppState) -> Result<Vec<PendingChange>, String> {
    Ok(read_pending_changes(state, None).await?.unwrap_or_default())
}

pub(crate) async fn read_pending_changes(
    state: &AppState,
    origin: Option<crate::EventOrigin>,
) -> Result<Option<Vec<PendingChange>>, String> {
    let _guard = state.entry_lock.lock().await;
    if origin.is_some_and(|origin| !state.origin_is_current(origin)) {
        return Ok(None);
    }
    if !state.anilist.lock().has_token() {
        return Ok(Some(vec![]));
    }
    summaries(state).map(Some)
}

fn summaries(state: &AppState) -> Result<Vec<PendingChange>, String> {
    pending_summaries(state, None)
}

fn pending_summaries(
    state: &AppState,
    media_id: Option<i64>,
) -> Result<Vec<PendingChange>, String> {
    let Some(account) = account_id(&state.db) else {
        return Ok(vec![]);
    };
    let score_format = state
        .db
        .cached_user()
        .map_err(|e| e.to_string())?
        .and_then(|user| user.score_format);
    let conn = state.db.0.lock();
    let mut stmt = conn
        .prepare(
            "SELECT CAST(p.payload AS BLOB),m.title_english,m.title_romaji,m.title_native,m.episodes,
                    CASE WHEN json_valid(p.payload) THEN CAST(json_extract(p.payload, '$.revision') AS TEXT) END, p.media_id,
                    e.media_id IS NULL
             FROM pending_change p LEFT JOIN media m ON m.id = p.media_id
             LEFT JOIN list_entry e ON e.media_id = p.media_id
             WHERE p.account_id = ? AND p.media_id BETWEEN ? AND ? ORDER BY p.media_id",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(
            [
                account,
                media_id.unwrap_or(i64::MIN),
                media_id.unwrap_or(i64::MAX),
            ],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    cached_title(row, 1)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, bool>(7)?,
                ))
            },
        )
        .map_err(|e| e.to_string())?;
    rows.map(|row| {
        let (payload, cached_title, episodes, revision, media_id, absent) = row.map_err(|e| e.to_string())?;
        let episodes = episodes.filter(|total| *total > 0);
        let Ok(p) = parse_pending(media_id, &payload) else {
            use sha2::{Digest, Sha256};
            return Ok(PendingChange {
                account_id: account,
                media_id,
                target_entry_id: None,
                absent_correction: None,
                revision: format!("damaged-{:x}", Sha256::digest(&payload)),
                title: cached_title.unwrap_or_else(|| format!("#{media_id}")),
                progress: None,
                needs_progress_correction: false,
                status: None,
                score: None,
                needs_score_correction: false,
                repeat: None,
                error: Some(DamagedPending.to_string()),
                conflict: true,
                deleting: false,
                damaged: true,
                missing_media: false,
            });
        };
        let mut p = p.replay_at_total(None, None, episodes);
        if let Some(review) = p.patch.review_status.take().filter(|review| review.total == episodes) {
            p.patch.status = review.status;
        }
        if episodes.is_some() && p.error.as_deref() == Some(LEGACY_COMPLETION_UNKNOWN) {
            p.error = Some("Review the episode and rewatch values for this older completion against AniList's current episode total before syncing.".into());
        }
        let title = cached_title.unwrap_or_else(|| {
            p
                .base
                .as_ref()
                .and_then(|entry| entry.media.as_ref())
                .map(crate::models::Media::display_title)
                .unwrap_or_else(|| format!("#{}", p.media_id))
        });
        let progress = (!p.deleting)
            .then(|| p.progress_for_total(episodes))
            .flatten();
        let error = p.summary_error(score_format.as_deref(), episodes);
        let needs_score_correction = p.needs_score_correction(score_format.as_deref());
        let forced_limit = p.forced_replacement_limit(episodes);
        let needs_progress_correction = p.excessive_progress(episodes) || forced_limit.is_some();
        let absent_correction = (absent
            && revision.as_ref().is_some_and(|value| !value.is_empty())
            && p.conflict
            && !p.deleting
            && !p.missing_media
            && p.error.as_deref() == Some(ENTRY_REPLACED)
            && p.patch.review_target.is_some_and(|target| target.entry_id.is_none())
            && (needs_progress_correction || needs_score_correction))
            .then(|| AbsentCorrection {
                episodes: forced_limit.or(episodes).or(p.rejected_total),
                score_format: score_format.clone(),
            });
        Ok(PendingChange {
            account_id: account,
            media_id: p.media_id,
            target_entry_id: p.target_entry_id(),
            absent_correction,
            revision: revision.unwrap_or_default(),
            title,
            progress,
            needs_progress_correction,
            status: (!p.deleting).then_some(p.patch.status).flatten(),
            score: p.patch.score.filter(|_| !p.deleting && !needs_score_correction),
            needs_score_correction,
            repeat: (!p.deleting).then_some(p.patch.repeat).flatten(),
            error,
            conflict: p.conflict,
            deleting: p.deleting,
            damaged: false,
            missing_media: p.missing_media,
        })
    })
    .collect()
}

pub async fn sync_pending_changes(state: &AppState) -> Result<Vec<PendingChange>, String> {
    let origin = state.origin();
    let token = state.anilist.lock().token();
    let _remote = state.remote_lock.lock().await;
    if state.anilist.lock().token() != token || !state.origin_is_current(origin) {
        return Err("Account changed".into());
    }
    if token.is_none() {
        return Ok(vec![]);
    }
    flush_from(state, origin).await?;
    let _guard = state.entry_lock.lock().await;
    if state.anilist.lock().token() != token || !state.origin_is_current(origin) {
        return Err("Account changed".into());
    }
    summaries(state)
}

pub(crate) async fn correct_absent_pending_change(
    displayed: &PendingChange,
    progress: Option<i64>,
    score: Option<f64>,
    state: &AppState,
) -> Result<(), String> {
    let origin = state.origin();
    let token = state.anilist.lock().token();
    let _remote = state.remote_lock.lock().await;
    let _guard = state.entry_lock.lock().await;
    let intent = crate::commands::write_origin_guard(state, origin, &token)?;
    let account = origin.account_id.ok_or("Not signed in")?;
    let media_id = displayed.media_id;
    let current = pending_summaries(state, Some(media_id))?
        .pop()
        .filter(|current| current.matches_action(displayed, true))
        .ok_or(PENDING_CHANGED)?;
    let correction = current.absent_correction.ok_or(PENDING_CHANGED)?;
    let mut pending = state
        .db
        .pending_change(account, media_id)
        .map_err(|e| e.to_string())?
        .ok_or(PENDING_CHANGED)?;
    let total = state
        .db
        .episode_total(media_id)
        .map_err(|e| e.to_string())?;
    let (status, _) = crate::commands::complete_progress_edit(None, progress, None, total, None);
    let patch = Patch {
        automatic_completion: status.as_ref().map(|_| AutomaticCompletion::new(None)),
        status,
        progress,
        score,
        ..Default::default()
    };
    pending
        .correct_replacement(&patch, correction.score_format, total, None)
        .map_err(|e| e.to_string())?;
    state
        .db
        .put_pending(account, &pending)
        .map_err(|e| e.to_string())?;
    drop(intent);
    entry_changed_from(state, origin, media_id);
    Ok(())
}

pub async fn resolve_displayed_pending_change(
    keep_local: bool,
    displayed: &PendingChange,
    state: &AppState,
) -> Result<(), String> {
    resolve_pending_target(displayed.media_id, keep_local, Some(displayed), state).await
}

#[cfg(test)]
pub(crate) async fn resolve_pending_change(
    media_id: i64,
    keep_local: bool,
    state: &AppState,
) -> Result<(), String> {
    resolve_pending_target(media_id, keep_local, None, state).await
}

#[cfg(test)]
use resolve_pending_change as resolve_pending_inner;

const PENDING_CHANGED: &str = "This saved change was updated. Review it before choosing a version.";

async fn resolve_pending_target(
    media_id: i64,
    keep_local: bool,
    displayed: Option<&PendingChange>,
    state: &AppState,
) -> Result<(), String> {
    let origin = state.origin();
    let token = state.anilist.lock().token();
    let _remote = state.remote_lock.lock().await;
    if token.is_none() || state.anilist.lock().token() != token || !state.origin_is_current(origin)
    {
        return Err("Account changed".into());
    }
    let _guard = state.entry_lock.lock().await;
    crate::commands::check_write_origin(state, origin, &token).map_err(|_| "Account changed")?;
    let account = account_id(&state.db).ok_or("Not signed in")?;
    let check_displayed = || -> Result<(), String> {
        if let Some(displayed) = displayed {
            if account != displayed.account_id
                || !pending_summaries(state, Some(media_id))?
                    .first()
                    .is_some_and(|current| current.matches_action(displayed, keep_local))
            {
                return Err(PENDING_CHANGED.into());
            }
        }
        Ok(())
    };
    check_displayed()?;
    let to_send = match state.db.pending_change(account, media_id) {
        Ok(Some(pending)) => {
            if displayed.is_some() && !pending.conflict {
                return Err(PENDING_CHANGED.into());
            }
            if pending.needs_cleanup_only() {
                return remove_acknowledged_pending(state, origin, &token, account, media_id);
            }
            if !keep_local && pending.missing_media {
                return keep_anilist_entry(state, origin, &token, account, media_id, None, None);
            }
            keep_local.then_some(pending)
        }
        Ok(None) => return Ok(()),
        Err(error) if error.is::<DamagedPending>() && !keep_local => None,
        Err(error) => return Err(error.to_string()),
    };
    if let Some(mut pending) = to_send {
        if pending.deleting {
            drop(_guard);
            return crate::commands::delete_entry_unlocked(&pending, true, state, origin)
                .await
                .map_err(String::from);
        }
        if pending.missing_media {
            return Err(
                "AniList no longer has this anime. Its saved change can be discarded.".into(),
            );
        }
        let al = state
            .anilist
            .lock()
            .for_intent(&state.auth_intent, origin.generation);
        drop(_guard);
        confirm_write_account(state, origin, &al, account).await?;
        check_pending_score_format(state, origin, &al, account, &mut pending).await?;
        let result = al
            .entry_by_media_id_with_episodes(media_id, state.cached_score_format()?.as_deref())
            .await;
        let _guard = state.entry_lock.lock().await;
        crate::commands::check_write_origin(state, origin, &token)?;
        check_displayed()?;
        let (remote, reported_episodes) = match result {
            Ok(pair) => pair,
            Err(e) => {
                if anilist::media_not_found(&e) {
                    let intent = crate::commands::write_origin_guard(state, origin, &token)?;
                    mark_media_missing_from(state, origin, intent, media_id, false)
                        .map_err(|e| e.to_string())?;
                }
                return Err(crate::commands::write_err(state, origin, &token, &e));
            }
        };
        cache_reported_episodes(state, origin, &token, media_id, reported_episodes)?;
        let remote = remote.map(|entry| remote_entry(media_id, entry));
        if cache_entry_replacement(state, origin, &token, account, &pending, remote.as_ref())? {
            return Err(PENDING_CHANGED.into());
        }
        let remote_episodes = reported_episodes.flatten();
        if !reconcile_queued_playback(
            state,
            origin,
            &token,
            account,
            &mut pending,
            remote_episodes,
        )? {
            return Err(crate::commands::EPISODE_EXCEEDS_TOTAL.into());
        }
        if displayed.is_some() || pending.rejected_progress.is_some() {
            let total = pending.replay_total(&state.db, reported_episodes)?;
            let replay = pending.replay_at_total(remote.as_ref(), remote_episodes, total);
            let progress = replay.progress_for_total(total);
            if let Some(displayed) = displayed {
                if let Err(error) = displayed.check_patch(progress, &replay.patch) {
                    let cached = pending.replay_at_total(None, None, total);
                    let review =
                        (cached.patch.status != replay.patch.status).then(|| ReviewStatus {
                            total,
                            status: replay.patch.status.clone(),
                        });
                    if pending.patch.review_status != review {
                        let intent = crate::commands::write_origin_guard(state, origin, &token)?;
                        pending.patch.review_status = review;
                        state
                            .db
                            .put_pending(account, &pending)
                            .map_err(|e| e.to_string())?;
                        drop(intent);
                        entry_changed_from(state, origin, media_id);
                    }
                    return Err(error);
                }
            }
            if let Some(entry) = remote.as_ref().filter(|entry| {
                pending.rejected_progress.is_some()
                    && pending
                        .overshoot_total(progress, remote_episodes, total)
                        .is_none()
                    && already_applied_at_progress(&replay, entry, progress)
            }) {
                drop(_guard);
                check_pending_score_format(state, origin, &al, account, &mut pending).await?;
                let _guard = state.entry_lock.lock().await;
                return acknowledge_remote_entry(state, origin, &token, account, entry.clone());
            }
        }
        drop(_guard);
        return send_pending(
            state,
            origin,
            &al,
            account,
            pending,
            remote,
            reported_episodes,
            false,
            displayed,
        )
        .await?
        .map_or(Ok(()), Err);
    }
    let al = state
        .anilist
        .lock()
        .for_intent(&state.auth_intent, origin.generation);
    drop(_guard);
    confirm_write_account(state, origin, &al, account).await?;
    let result = al
        .entry_by_media_id_with_episodes(media_id, state.cached_score_format()?.as_deref())
        .await;
    let _guard = state.entry_lock.lock().await;
    crate::commands::check_write_origin(state, origin, &token)?;
    check_displayed()?;
    let (remote, total) = match result {
        Ok(pair) => pair,
        Err(e) if anilist::media_not_found(&e) => (None, None),
        Err(e) => return Err(crate::commands::write_err(state, origin, &token, &e)),
    };
    let entry = remote.map(|remote| remote_entry(media_id, remote));
    keep_anilist_entry(state, origin, &token, account, media_id, entry, total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Media, User};
    use parking_lot::Mutex;
    use serde_json::json;
    use std::{path::Path, sync::Arc};

    #[path = "entry_recovery_tests.rs"]
    mod entry_recovery_tests;

    fn state(mut api: anilist::AniList, db: Db) -> AppState {
        api.record_viewer(7);
        AppState {
            anilist: Mutex::new(api),
            db: Arc::new(db),
            user: Mutex::new(None),
            auth_intent: tokio::sync::watch::channel(0).0,
            entry_lock: Default::default(),
            remote_lock: Default::default(),
            matchers: Mutex::new(Arc::new(vec![])),
            library_cache: Default::default(),
            events: tokio::sync::broadcast::channel(128).0,
            last_auth_expired: Mutex::new(None),
            last_now_playing: Mutex::new(None),
            last_tracking_prompt: Mutex::new(None),
            staged_progress: Mutex::new(None),
        }
    }

    fn seed(state: &AppState) {
        state
            .db
            .replace_account(
                "test-session",
                &User {
                    id: 7,
                    name: "Tester".into(),
                    score_format: Some("POINT_100".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        state
            .db
            .upsert_media(&Media {
                id: 1,
                episodes: Some(12),
                title_english: Some("Test show".into()),
                ..Default::default()
            })
            .unwrap();
        state
            .db
            .upsert_entry(&ListEntry {
                id: Some(22),
                media_id: 1,
                progress: 3,
                status: "CURRENT".into(),
                score: Some(0.0),
                ..Default::default()
            })
            .unwrap();
    }

    fn remote(progress: i64) -> serde_json::Value {
        json!({"id":22,"mediaId":1,"status":"CURRENT","progress":progress,"score":0,"repeat":0})
    }

    fn viewer(format: &str) -> serde_json::Value {
        json!({"data":{"Viewer":{"id":7,"name":"Tester","mediaListOptions":{"scoreFormat":format}}}})
    }

    #[tokio::test]
    async fn conflict_actions_are_bound_to_the_displayed_account_and_revision() {
        let (api, mut requests) = anilist::mock_api(vec![]).await;
        let state = state(api, Db::open(Path::new(":memory:")).unwrap());
        seed(&state);
        let (_, mut pending, _) = stage(
            &state,
            1,
            Patch {
                status: Some("COMPLETED".into()),
                progress: Some(14),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        pending.record_conflict(PROGRESS_EXCEEDS_TOTAL.into());
        state.db.put_pending(7, &pending).unwrap();
        let displayed = summaries(&state).unwrap().remove(0);
        assert_eq!(displayed.account_id, 7);
        assert!(displayed.conflict);
        assert_eq!(
            resolve_displayed_pending_change(
                false,
                &PendingChange {
                    account_id: 8,
                    ..displayed.clone()
                },
                &state
            )
            .await
            .unwrap_err(),
            PENDING_CHANGED
        );

        let corrected = crate::commands::save_entry_inner(
            &state,
            1,
            Some("PAUSED".into()),
            Some(4),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(corrected.status, "PAUSED");
        let current = summaries(&state).unwrap().remove(0);
        assert_ne!(current.revision, displayed.revision);
        assert!(!current.conflict);
        for keep_local in [false, true] {
            assert_eq!(
                resolve_displayed_pending_change(keep_local, &displayed, &state)
                    .await
                    .unwrap_err(),
                PENDING_CHANGED
            );
        }
        assert_eq!(summaries(&state).unwrap()[0].revision, current.revision);
        assert_eq!(state.db.get_entry(1).unwrap().unwrap().status, "PAUSED");
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn conflict_send_surfaces_status_inferred_from_remote_completion() {
        let mut completed = remote(12);
        completed["status"] = json!("COMPLETED");
        let lookup = (
            200,
            json!({"data":{"Media":{"id":1,"episodes":12,"mediaListEntry":completed}}}),
        );
        let (api, mut requests) = anilist::mock_api(vec![
            lookup.clone(),
            lookup.clone(),
            lookup,
            (200, json!({"data":{"SaveMediaListEntry":remote(4)}})),
        ])
        .await;
        let state = state(api, Db::open(Path::new(":memory:")).unwrap());
        seed(&state);
        stage(
            &state,
            1,
            Patch {
                progress: Some(4),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();

        flush_unlocked(&state).await.unwrap();
        requests.try_recv().unwrap();
        let displayed = summaries(&state).unwrap().remove(0);
        assert!(displayed.conflict);
        assert_eq!(
            (displayed.progress, displayed.status.as_deref()),
            (Some(4), None)
        );
        assert_eq!(
            resolve_displayed_pending_change(true, &displayed, &state)
                .await
                .unwrap_err(),
            PENDING_CHANGED
        );
        requests.try_recv().unwrap();
        assert!(requests.try_recv().is_err());

        let refreshed = summaries(&state).unwrap().remove(0);
        assert_ne!(refreshed.revision, displayed.revision);
        assert_eq!(
            (refreshed.progress, refreshed.status.as_deref()),
            (Some(4), Some("CURRENT"))
        );
        resolve_displayed_pending_change(true, &refreshed, &state)
            .await
            .unwrap();
        requests.try_recv().unwrap();
        let write = requests.try_recv().unwrap();
        assert_eq!(write["variables"]["status"], "CURRENT");
        assert_eq!(write["variables"]["progress"], 4);
        assert!(state.db.pending(7).unwrap().is_empty());
    }

    #[tokio::test]
    async fn reselecting_completed_preserves_an_inferred_rewatch() {
        for playback in [false, true] {
            let mut repeating = remote(11);
            repeating["status"] = json!("REPEATING");
            repeating["repeat"] = json!(2);
            let mut completed = remote(12);
            completed["status"] = json!("COMPLETED");
            completed["repeat"] = json!(3);
            let (api, mut requests) = anilist::mock_api(vec![
                (
                    200,
                    json!({"data":{"Media":{"id":1,"episodes":12,"mediaListEntry":repeating}}}),
                ),
                (200, json!({"data":{"SaveMediaListEntry":completed}})),
            ])
            .await;
            let state = state(api, Db::open(Path::new(":memory:")).unwrap());
            seed(&state);
            state.db.cache_episode_total(1, Some(12)).unwrap();
            let mut before = state.db.get_entry(1).unwrap().unwrap();
            before.status = "REPEATING".into();
            before.progress = 11;
            before.repeat = 2;
            state.db.upsert_entry(&before).unwrap();
            let patch = Patch {
                progress: Some(12),
                status: Some("COMPLETED".into()),
                repeat: Some(3),
                automatic_completion: (!playback).then(AutomaticCompletion::default),
                ..Default::default()
            };
            let mut pending = stage(&state, 1, patch).unwrap().unwrap().1;
            if playback {
                pending.playback = true;
                state.db.put_pending(7, &pending).unwrap();
            }
            let projected = current_entry(&state, 1).unwrap().unwrap();
            assert_eq!(
                (
                    projected.status.as_str(),
                    projected.progress,
                    projected.repeat
                ),
                ("COMPLETED", 12, 3)
            );
            let saved = crate::commands::save_entry_inner(
                &state,
                1,
                Some("COMPLETED".into()),
                Some(12),
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(
                (saved.status.as_str(), saved.progress, saved.repeat),
                ("COMPLETED", 12, 3)
            );
            assert_eq!(summaries(&state).unwrap()[0].repeat, Some(3));
            flush_unlocked(&state).await.unwrap();
            requests.try_recv().unwrap();
            assert_eq!(requests.try_recv().unwrap()["variables"]["repeat"], 3);
            assert!(state.db.pending(7).unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn unknown_total_progress_edit_on_queued_completion_preserves_explicit_values() {
        for use_stepper in [false, true] {
            let mut completed = remote(if use_stepper { 4 } else { 5 });
            completed["status"] = json!("COMPLETED");
            if !use_stepper {
                completed["repeat"] = json!(4);
            }
            let (api, mut requests) = anilist::mock_api(vec![
                (503, json!({"errors":[{"message":"Offline"}]})),
                (
                    200,
                    json!({"data":{"Media":{"id":1,"episodes":null,"mediaListEntry":remote(3)}}}),
                ),
                (200, json!({"data":{"SaveMediaListEntry":completed}})),
            ])
            .await;
            let state = state(api, Db::open(Path::new(":memory:")).unwrap());
            seed(&state);
            state.db.cache_episode_total(1, None).unwrap();

            let queued = crate::commands::save_entry_inner(
                &state,
                1,
                Some("COMPLETED".into()),
                None,
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!((queued.status.as_str(), queued.progress), ("COMPLETED", 3));
            requests.try_recv().unwrap();

            let edited = if use_stepper {
                crate::commands::set_progress_inner(&state, 1, 4, Some(3))
                    .await
                    .unwrap()
            } else {
                crate::commands::save_entry_inner(&state, 1, None, Some(5), None, Some(4))
                    .await
                    .unwrap()
            };
            let expected_progress = if use_stepper { 4 } else { 5 };
            let expected_repeat = if use_stepper { 0 } else { 4 };
            assert_eq!(
                (edited.status.as_str(), edited.progress, edited.repeat),
                ("COMPLETED", expected_progress, expected_repeat)
            );
            let displayed = summaries(&state).unwrap().remove(0);
            assert!(!displayed.conflict);
            assert_eq!(displayed.progress, Some(expected_progress));
            assert_eq!(displayed.status.as_deref(), Some("COMPLETED"));
            assert_eq!(displayed.repeat, (!use_stepper).then_some(4));

            flush_unlocked(&state).await.unwrap();
            requests.try_recv().unwrap();
            let write = requests.try_recv().unwrap();
            assert_eq!(write["variables"]["status"], "COMPLETED");
            assert_eq!(write["variables"]["progress"], expected_progress);
            assert_eq!(
                write["variables"].get("repeat"),
                (!use_stepper).then_some(json!(4)).as_ref()
            );
            assert!(state.db.pending(7).unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn replacement_snapshot_preserves_remote_rewatches_and_requires_resolution() {
        for keep_local in [false, true] {
            let mut replacement = remote(3);
            replacement["id"] = json!(33);
            replacement["repeat"] = json!(1);
            let lookup = json!({"data":{"Media":{"id":1,"mediaListEntry":replacement}}});
            let snapshot = json!({"data":{"MediaListCollection":{"user":{"id":7},
                "hasNextChunk":false,"lists":[{"entries":[replacement]}]}}});
            let mut replies = vec![
                (503, json!({"errors":[{"message":"Unavailable"}]})),
                (
                    500,
                    json!({"errors":[{"status":500,"message":"Entry temporarily unavailable"}]}),
                ),
                (200, snapshot),
                (200, viewer("POINT_100")),
                (200, lookup.clone()),
            ];
            if keep_local {
                replies.push((503, json!({"errors":[{"message":"Unavailable"}]})));
                replies.push((200, lookup));
                replacement["repeat"] = json!(5);
                replies.push((200, json!({"data":{"SaveMediaListEntry":replacement}})));
            }
            let (api, mut requests) = anilist::mock_api(replies).await;
            let path = std::env::temp_dir().join(format!(
                "kurisu-replaced-entry-{}-{}.db",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap(),
            ));
            let state = Arc::new(state(api, Db::open(&path).unwrap()));
            seed(&state);
            let saved = crate::commands::save_entry_inner(&state, 1, None, None, None, Some(5))
                .await
                .unwrap();
            assert_eq!((saved.id, saved.repeat), (Some(22), 5));
            let entries = crate::commands::sync_my_list(&state).await.unwrap();
            assert_eq!((entries[0].id, entries[0].repeat), (Some(33), 1));
            let pending = state.db.pending_change(7, 1).unwrap().unwrap();
            assert!(pending.conflict);
            assert_eq!(pending.error.as_deref(), Some(ENTRY_REPLACED));
            assert_eq!(pending.base.unwrap().id, Some(22));
            assert_eq!(pending.patch.repeat, Some(5));
            let reopened = Db::open(&path).unwrap();
            assert!(reopened.pending_change(7, 1).unwrap().unwrap().conflict);
            assert_eq!(reopened.get_entry(1).unwrap().unwrap().repeat, 1);
            drop(reopened);
            let reads = crate::commands::local_entry_updates(vec![1], 7, &state)
                .await
                .unwrap();
            assert_eq!(reads[0].as_ref().unwrap().repeat, 1);
            assert!(crate::commands::local_entry_updates(vec![1], 8, &state)
                .await
                .is_err());
            assert!(
                crate::commands::save_entry_inner(&state, 1, None, None, None, Some(6))
                    .await
                    .unwrap_err()
                    .contains("Choose which version")
            );
            flush_background(&state).await.unwrap();
            assert_eq!(requests.try_recv().unwrap()["variables"]["id"], 22);
            assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
            assert!(requests.try_recv().unwrap()["query"]
                .as_str()
                .unwrap()
                .contains("MediaListCollection"));
            assert!(requests.try_recv().unwrap()["query"]
                .as_str()
                .unwrap()
                .contains("Viewer"));
            assert!(requests.try_recv().is_err());
            if keep_local {
                assert!(resolve_pending_inner(1, true, &state)
                    .await
                    .unwrap_err()
                    .contains("Unavailable"));
                assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
                assert_eq!(requests.try_recv().unwrap()["variables"]["id"], 33);
                let retained = state.db.pending_change(7, 1).unwrap().unwrap();
                assert_eq!(retained.error.as_deref(), Some(ENTRY_REPLACED));
                assert!(retained.retry_error.is_some());
                assert_eq!(
                    crate::commands::get_entry(1, &state)
                        .await
                        .unwrap()
                        .unwrap()
                        .repeat,
                    1
                );
            }
            resolve_pending_inner(1, keep_local, &state).await.unwrap();
            assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
            if keep_local {
                assert_eq!(
                    requests.try_recv().unwrap()["variables"],
                    json!({"id":33,"repeat":5,"scoreFormat":"POINT_100"})
                );
            }
            assert!(requests.try_recv().is_err());
            let entry = state.db.get_entry(1).unwrap().unwrap();
            assert_eq!(
                (entry.id, entry.repeat),
                (Some(33), if keep_local { 5 } else { 1 })
            );
            assert!(state.db.pending(7).unwrap().is_empty());
            drop(state);
            std::fs::remove_file(path).unwrap();
        }
    }

    async fn queue_completion_before_total_increases(state: &AppState) {
        seed(state);
        let entry =
            crate::commands::save_entry_inner(state, 1, Some("COMPLETED".into()), None, None, None)
                .await
                .unwrap();
        assert_eq!((entry.status.as_str(), entry.progress), ("COMPLETED", 12));
        assert_eq!(state.db.pending(7).unwrap()[0].patch.progress, Some(12));
    }

    async fn assert_replayed_completion_uses_new_total(
        before: serde_json::Value,
        mutation_progress: Option<i64>,
    ) {
        let expected = mutation_progress.unwrap_or(13);
        let mut saved = remote(expected);
        saved["status"] = json!("COMPLETED");
        let mut replies = vec![
            (503, json!({"errors":[{"message":"Unavailable"}]})),
            (
                200,
                json!({"data":{"Media":{"id":1,"episodes":13,"mediaListEntry":before}}}),
            ),
        ];
        if mutation_progress.is_some() {
            replies.push((200, json!({"data":{"SaveMediaListEntry":saved}})));
            if expected != 13 {
                replies.push((
                    200,
                    json!({"data":{"Media":{"id":1,"episodes":expected,"mediaListEntry":saved}}}),
                ));
            }
        }
        let (api, mut requests) = anilist::mock_api(replies).await;
        let state = state(api, Db::open(Path::new(":memory:")).unwrap());
        queue_completion_before_total_increases(&state).await;
        let mut events = state.events.subscribe();

        flush_unlocked(&state).await.unwrap();

        requests.try_recv().unwrap();
        requests.try_recv().unwrap();
        if mutation_progress.is_some() {
            assert_eq!(
                requests.try_recv().unwrap()["variables"],
                json!({"id":22,"progress":13,"status":"COMPLETED","scoreFormat":"POINT_100"})
            );
            if expected != 13 {
                assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
            }
        }
        assert!(requests.try_recv().is_err());
        let entry = state.db.get_entry(1).unwrap().unwrap();
        assert_eq!(
            (entry.status.as_str(), entry.progress),
            ("COMPLETED", expected)
        );
        assert_eq!(entry.media.unwrap().episodes, Some(expected));
        let crate::EventKind::EpisodeUpdated(published) = events.try_recv().unwrap().kind else {
            panic!("expected a replayed entry update");
        };
        assert_eq!(published.progress, expected);
        assert_eq!(published.media.unwrap().episodes, Some(expected));
        assert!(state.db.pending(7).unwrap().is_empty());
    }

    #[tokio::test]
    async fn queued_completion_replay_sends_the_updated_episode_total() {
        assert_replayed_completion_uses_new_total(remote(3), Some(13)).await;
    }

    fn score_reentry_baseline(
        state: &AppState,
        format: &str,
        score: f64,
        queued_score: Option<f64>,
    ) -> ListEntry {
        seed(state);
        let mut user = state.db.cached_user().unwrap().unwrap();
        user.score_format = Some(format.into());
        state.db.replace_account("test-session", &user).unwrap();
        let mut base = state.db.get_entry(1).unwrap().unwrap();
        base.score = Some(score);
        state.db.upsert_entry(&base).unwrap();
        let (_, pending, _) = stage(
            state,
            1,
            Patch {
                progress: Some(4),
                score: queued_score,
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        local_entry(state, &pending).unwrap();
        base
    }

    fn refresh_score_reentry_cache(state: &AppState, format: &str, score: f64) {
        let mut user = state.db.cached_user().unwrap().unwrap();
        user.score_format = Some(format.into());
        state.db.replace_account("test-session", &user).unwrap();
        let mut cached = state.db.get_entry(1).unwrap().unwrap();
        cached.score = Some(score);
        state.db.upsert_entry(&cached).unwrap();
    }

    #[tokio::test]
    async fn score_reentry_compares_the_offline_baseline_without_false_conflicts() {
        for (old_format, old_score, new_format, remote_score, desired) in [
            ("POINT_100", 81.0, "POINT_10_DECIMAL", 8.1, 9.0),
            ("POINT_10_DECIMAL", 8.1, "POINT_100", 81.0, 90.0),
        ] {
            for queued_score in [None, Some(old_score)] {
                let mut snapshot = remote(3);
                snapshot["score"] = json!(remote_score);
                let mut saved = remote(4);
                saved["score"] = json!(desired);
                let (api, mut requests) = anilist::mock_api(vec![
                    (200, viewer(new_format)),
                    (
                        200,
                        json!({"data":{"Media":{"id":1,"mediaListEntry":snapshot}}}),
                    ),
                    (200, viewer(new_format)),
                    (200, json!({"data":{"SaveMediaListEntry":saved}})),
                    (200, viewer(new_format)),
                ])
                .await;
                let state = state(api, Db::open(Path::new(":memory:")).unwrap());
                let base = score_reentry_baseline(&state, old_format, old_score, queued_score);
                refresh_score_reentry_cache(&state, new_format, remote_score);
                let mut pending = state.db.pending(7).unwrap().remove(0);
                pending.conflict = true;
                pending.error = Some(SCORE_FORMAT_ERROR.into());
                // Re-entry must also work after restoring a saved offline change.
                let restored =
                    serde_json::from_str(&serde_json::to_string(&pending).unwrap()).unwrap();
                state.db.put_pending(7, &restored).unwrap();

                let entry =
                    crate::commands::save_entry_inner(&state, 1, None, None, Some(desired), None)
                        .await
                        .unwrap();
                assert_eq!(entry.score, Some(desired));
                let pending = state.db.pending(7).unwrap().remove(0);
                assert!(!pending.conflict);
                assert!(pending.error.is_none());
                assert_eq!(pending.base_score_format.as_deref(), Some(old_format));
                assert_eq!(pending.score_format.as_deref(), Some(new_format));
                assert_eq!(serde_json::to_value(&pending.base).unwrap(), json!(base));

                flush_unlocked(&state).await.unwrap();
                assert!(state.db.pending(7).unwrap().is_empty());
                let cached = state.db.get_entry(1).unwrap().unwrap();
                assert_eq!((cached.progress, cached.score), (4, Some(desired)));
                let mut mutations = Vec::new();
                while let Ok(request) = requests.try_recv() {
                    if request["query"].as_str().unwrap().contains("mutation") {
                        mutations.push(request["variables"].clone());
                    }
                }
                assert_eq!(
                    mutations,
                    vec![json!({"id":22,"progress":4,"score":desired,"scoreFormat":new_format})]
                );
            }
        }
    }

    #[tokio::test]
    async fn keep_local_checks_score_scale_before_acknowledging_a_progress_conflict() {
        let mut rejected = remote(3);
        rejected["score"] = json!(4);
        let mut applied = rejected.clone();
        applied["progress"] = json!(5);
        let (api, mut requests) = anilist::mock_api(vec![
            (200, viewer("POINT_100")),
            (200, json!({"data":{"SaveMediaListEntry":rejected}})),
            (200, viewer("POINT_100")),
            (
                200,
                json!({"data":{"Media":{"id":1,"episodes":12,"mediaListEntry":applied}}}),
            ),
            (200, viewer("POINT_10_DECIMAL")),
        ])
        .await;
        let state = state(api, Db::open(Path::new(":memory:")).unwrap());
        seed(&state);
        crate::commands::save_entry_inner(&state, 1, None, Some(5), Some(4.0), None)
            .await
            .unwrap();
        assert!(state.db.pending(7).unwrap()[0].rejected_progress.is_some());

        assert_eq!(
            resolve_pending_change(1, true, &state).await.unwrap_err(),
            SCORE_FORMAT_ERROR
        );
        let pending = state.db.pending(7).unwrap().remove(0);
        assert!(pending.conflict);
        assert_eq!(pending.patch.score, Some(4.0));
        assert_eq!(pending.patch.progress, Some(5));
        assert_eq!(pending.error.as_deref(), Some(SCORE_FORMAT_ERROR));
        crate::commands::save_entry_inner(&state, 1, None, Some(4), None, None)
            .await
            .unwrap();
        let corrected = state.db.pending(7).unwrap().remove(0);
        assert!(corrected.conflict);
        assert_eq!(corrected.error, pending.error);
        assert_eq!(corrected.score_format, pending.score_format);
        assert_eq!(corrected.base_score_format, pending.base_score_format);
        let mut mutations = 0;
        while let Ok(request) = requests.try_recv() {
            mutations += usize::from(request["query"].as_str().unwrap().starts_with("mutation"));
        }
        assert_eq!(mutations, 1);
    }

    fn seed_pending_batch(state: &AppState, count: i64) {
        seed(state);
        for media_id in 1..=count {
            state
                .db
                .upsert_entry(&ListEntry {
                    id: Some(media_id + 21),
                    media_id,
                    progress: 3,
                    status: "CURRENT".into(),
                    ..Default::default()
                })
                .unwrap();
            let (_, pending, _) = stage(
                state,
                media_id,
                Patch {
                    progress: Some(4),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
            local_entry(state, &pending).unwrap();
        }
    }

    fn batch_replies(count: i64) -> Vec<(u16, serde_json::Value)> {
        (1..=count)
            .flat_map(|media_id| {
                let mut before = remote(3);
                before["id"] = json!(media_id + 21);
                before["mediaId"] = json!(media_id);
                let mut after = before.clone();
                after["progress"] = json!(4);
                [
                    (
                        200,
                        json!({"data":{"Media":{"id":media_id,"mediaListEntry":before}}}),
                    ),
                    (200, json!({"data":{"SaveMediaListEntry":after}})),
                ]
            })
            .collect()
    }

    async fn enqueue_waiter<F: std::future::Future>(future: std::pin::Pin<&mut F>) {
        let mut future = future;
        std::future::poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }

    #[tokio::test]
    async fn background_sync_stops_when_its_account_or_token_changes() {
        for (account, token) in [
            (9, Some("other-session")),
            (9, Some("test-session")),
            (7, Some("other-session")),
            (7, None),
        ] {
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                let gate = Arc::new(tokio::sync::Semaphore::new(0));
                let (api, mut requests) =
                    anilist::mock_api_gated(batch_replies(1), Some(gate.clone())).await;
                let state = Arc::new(state(api, Db::open(Path::new(":memory:")).unwrap()));
                seed_pending_batch(&state, 2);
                let worker_state = state.clone();
                let worker = tokio::spawn(async move { flush_background(&worker_state).await });
                requests.recv().await.unwrap();
                let mut foreground = Box::pin(async {
                    let _remote = state.remote_lock.lock().await;
                    let _guard = state.entry_lock.lock().await;
                    assert!(state.db.pending_change(7, 1).unwrap().is_none());
                    state
                        .db
                        .replace_account(
                            token.unwrap_or(""),
                            &User {
                                id: account,
                                name: "Synthetic account".into(),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                    state.anilist.lock().set_token(token.map(str::to_string));
                    if account != 7 {
                        stage(
                            &state,
                            2,
                            Patch {
                                progress: Some(9),
                                ..Default::default()
                            },
                        )
                        .unwrap();
                    }
                });
                enqueue_waiter(foreground.as_mut()).await;
                gate.add_permits(2);
                let ((), synced) = tokio::join!(foreground, worker);
                synced.unwrap().unwrap();
                assert_eq!(
                    requests.recv().await.unwrap()["variables"],
                    json!({"id":22,"progress":4,"scoreFormat":"POINT_100"})
                );
                assert!(requests.try_recv().is_err());
                assert_eq!(
                    state
                        .db
                        .pending_change(7, 2)
                        .unwrap()
                        .unwrap()
                        .patch
                        .progress,
                    Some(4)
                );
                if account != 7 {
                    assert_eq!(
                        state
                            .db
                            .pending_change(account, 2)
                            .unwrap()
                            .unwrap()
                            .patch
                            .progress,
                        Some(9)
                    );
                    assert!(state.db.entries_with_media().unwrap().is_empty());
                }
            })
            .await
            .unwrap();
        }
    }

    async fn wrong_entry_save_reply_preserves_pending(action: &str) {
        let mut baseline = remote(3);
        baseline["score"] = json!(37);
        let mut applied = baseline.clone();
        applied["progress"] = json!(4);
        let mut unrelated = remote(4);
        unrelated["id"] = json!(999);
        unrelated["score"] = json!(91);
        unrelated["repeat"] = json!(6);
        let mut replies = vec![];
        if action != "save" {
            replies.push((
                200,
                json!({"data":{"Media":{"id":1,"mediaListEntry":baseline}}}),
            ));
        }
        replies.push((200, json!({"data":{"SaveMediaListEntry":unrelated}})));
        replies.push((
            200,
            json!({"data":{"Media":{"id":1,"mediaListEntry":applied}}}),
        ));
        let (api, mut requests) = anilist::mock_api(replies).await;
        let state = state(api, Db::open(Path::new(":memory:")).unwrap());
        seed(&state);
        let mut entry = state.db.get_entry(1).unwrap().unwrap();
        entry.score = Some(37.0);
        state.db.upsert_entry(&entry).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            if action == "save" {
                let saved = crate::commands::save_entry_inner(&state, 1, None, Some(4), None, None)
                    .await
                    .unwrap();
                assert_eq!(saved.id, Some(22));
            } else {
                let (_, pending, _) = stage(
                    &state,
                    1,
                    Patch {
                        progress: Some(4),
                        ..Default::default()
                    },
                )
                .unwrap()
                .unwrap();
                local_entry(&state, &pending).unwrap();
                let result = if action == "retry" {
                    let _remote = state.remote_lock.lock().await;
                    flush_unlocked(&state).await
                } else {
                    resolve_pending_inner(1, true, &state).await
                };
                assert!(result.unwrap_err().contains("entry 999 instead of 22"));
                let lookup = requests.recv().await.unwrap();
                assert_eq!(
                    lookup["variables"],
                    json!({"mediaId":1,"scoreFormat":"POINT_100"})
                );
            }
            let cached = state.db.get_entry(1).unwrap().unwrap();
            assert_eq!(
                (cached.id, cached.progress, cached.repeat),
                (Some(22), 4, 0)
            );
            assert_eq!(cached.score, Some(37.0));
            let mut changes = state.db.pending(7).unwrap();
            assert_eq!(changes.len(), 1);
            let pending = changes.remove(0);
            assert_eq!(pending.base.as_ref().unwrap().id, Some(22));
            assert_eq!(pending.patch.progress, Some(4));
            assert!(!pending.conflict);
            assert!(!pending.missing_media);
            assert!(pending.error.unwrap().contains("entry 999 instead of 22"));
            assert_eq!(
                state.anilist.lock().token().as_deref(),
                Some("test-session")
            );
            assert_eq!(state.db.cached_user().unwrap().unwrap().id, 7);
            assert_eq!(
                requests.recv().await.unwrap()["variables"],
                json!({"id":22,"progress":4,"scoreFormat":"POINT_100"})
            );
            {
                let _remote = state.remote_lock.lock().await;
                flush_unlocked(&state).await.unwrap();
            }
            assert!(state.db.pending(7).unwrap().is_empty());
            let cached = state.db.get_entry(1).unwrap().unwrap();
            assert_eq!(
                (cached.id, cached.progress, cached.repeat),
                (Some(22), 4, 0)
            );
            assert_eq!(cached.score, Some(37.0));
            assert_eq!(
                requests.recv().await.unwrap()["variables"],
                json!({"mediaId":1,"scoreFormat":"POINT_100"})
            );
            assert!(requests.try_recv().is_err());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn wrong_entry_replies_preserve_identity_and_pending_intent() {
        for action in ["save", "retry", "resolve"] {
            wrong_entry_save_reply_preserves_pending(action).await;
        }
    }

    #[tokio::test]
    async fn automatic_progress_preserves_remote_scores_and_completes_rewatches_once() {
        for repeating in [false, true] {
            let (progress, episode) = if repeating { (11, 12) } else { (3, 4) };
            let mut before = remote(progress);
            before["score"] = json!(9);
            if repeating {
                before["status"] = json!("REPEATING");
                before["repeat"] = json!(2);
            }
            let mut after = before.clone();
            after["progress"] = json!(episode);
            if repeating {
                after["status"] = json!("COMPLETED");
                after["repeat"] = json!(3);
            }
            let (api, mut requests) = anilist::mock_api(vec![
                (
                    200,
                    json!({"data":{"Media":{"id":1,"mediaListEntry":before}}}),
                ),
                (200, json!({"data":{"SaveMediaListEntry":after}})),
            ])
            .await;
            let state = state(api, Db::open(Path::new(":memory:")).unwrap());
            seed(&state);
            if repeating {
                let mut entry = state.db.get_entry(1).unwrap().unwrap();
                entry.progress = progress;
                entry.status = "REPEATING".into();
                entry.repeat = 2;
                state.db.upsert_entry(&entry).unwrap();
            }
            let entry =
                crate::commands::watcher_set_progress(&state, 1, episode, Some("test-session"))
                    .await
                    .unwrap()
                    .unwrap();
            let lookup = requests.recv().await.unwrap();
            assert_eq!(
                lookup["variables"],
                json!({"mediaId":1,"scoreFormat":"POINT_100"})
            );
            let saved = requests.recv().await.unwrap();
            assert_eq!(
                saved["variables"],
                if repeating {
                    json!({"id":22,"progress":12,"status":"COMPLETED","repeat":3,"scoreFormat":"POINT_100"})
                } else {
                    json!({"id":22,"progress":4,"scoreFormat":"POINT_100"})
                }
            );
            assert_eq!(entry.score, Some(9.0));
            assert_eq!(entry.repeat, if repeating { 3 } else { 0 });
            let cached = state.db.get_entry(1).unwrap().unwrap();
            assert_eq!(
                (
                    cached.status.as_str(),
                    cached.progress,
                    cached.score,
                    cached.repeat
                ),
                (
                    if repeating { "COMPLETED" } else { "CURRENT" },
                    episode,
                    Some(9.0),
                    if repeating { 3 } else { 0 }
                )
            );
            assert!(state.db.pending(7).unwrap().is_empty());
            assert!(crate::commands::watcher_set_progress(
                &state,
                1,
                episode,
                Some("test-session")
            )
            .await
            .unwrap()
            .is_none());
            assert!(requests.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn confirmed_completion_keeps_old_cache_consistent_when_the_total_write_fails() {
        for scored in [false, true] {
            let mut completed = remote(13);
            completed["status"] = json!("COMPLETED");
            let mut replies = Vec::new();
            if scored {
                completed["score"] = json!(80);
                replies.push((200, viewer("POINT_100")));
            }
            replies.extend([
                (200, json!({"data":{"SaveMediaListEntry":completed}})),
                (
                    200,
                    json!({"data":{"Media":{"id":1,"episodes":13,"mediaListEntry":completed}}}),
                ),
            ]);
            if scored {
                replies.push((200, viewer("POINT_100")));
            }
            let (api, mut requests) = anilist::mock_api(replies).await;
            let state = state(api, Db::open(Path::new(":memory:")).unwrap());
            seed(&state);
            state
                .db
                .0
                .lock()
                .execute_batch(
                    "CREATE TRIGGER refuse_new_total BEFORE INSERT ON media WHEN NEW.episodes = 13
                 BEGIN SELECT RAISE(FAIL, 'fixture total failure'); END;",
                )
                .unwrap();

            let error = crate::commands::save_entry_inner(
                &state,
                1,
                Some("COMPLETED".into()),
                None,
                scored.then_some(80.0),
                None,
            )
            .await
            .unwrap_err();
            assert!(error.contains("fixture total failure"), "{error}");
            let entry = state.db.get_entry(1).unwrap().unwrap();
            assert_eq!((entry.status.as_str(), entry.progress), ("CURRENT", 3));
            assert_eq!(state.db.episode_total(1).unwrap(), Some(12));
            assert!(
                state.db.pending(7).unwrap()[0].needs_cleanup_only(),
                "scored={scored}"
            );
            flush_background(&state).await.unwrap();
            assert!(state.db.pending(7).unwrap().is_empty());
            if scored {
                assert!(requests.try_recv().unwrap()["query"]
                    .as_str()
                    .unwrap()
                    .contains("Viewer"));
            }
            assert_eq!(requests.try_recv().unwrap()["variables"]["progress"], 12);
            assert_eq!(requests.try_recv().unwrap()["variables"]["mediaId"], 1);
            if scored {
                assert!(requests.try_recv().unwrap()["query"]
                    .as_str()
                    .unwrap()
                    .contains("Viewer"));
            }
            assert!(requests.try_recv().is_err());
        }
    }

    fn seed_competing_title(state: &AppState) {
        seed(state);
        let mut media = state.db.get_media(1).unwrap().unwrap();
        media.id = 2;
        state.db.upsert_media(&media).unwrap();
        state
            .db
            .upsert_entry(&ListEntry {
                id: Some(23),
                media_id: 2,
                status: "REPEATING".into(),
                ..Default::default()
            })
            .unwrap();
        state.refresh_matchers();
        assert_title_winner(state, 1);
    }

    fn assert_title_winner(state: &AppState, expected: i64) {
        let matchers = state.matchers.lock();
        let mut ids: Vec<_> = matchers.iter().map(|m| m.media_id).collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2]);
        let winner = crate::recognize::match_title(&matchers, "Test show - 04.mkv", "");
        assert_eq!(winner.map(|m| m.media_id), Some(expected));
    }

    #[tokio::test]
    async fn foreground_save_ranks_the_acknowledged_or_restored_status() {
        use std::time::Duration;

        for (accepted, fail_ack) in [(false, false), (false, true), (true, true), (true, false)] {
            let mut responses = vec![if accepted {
                let mut saved = remote(3);
                saved["status"] = json!("PAUSED");
                (200, json!({"data":{"SaveMediaListEntry":saved}}))
            } else {
                (
                    400,
                    json!({"errors":[{"message":"Invalid status","status":400}]}),
                )
            }];
            if !accepted && fail_ack {
                responses.push((
                    200,
                    json!({"data":{"Media":{"id":1,"mediaListEntry":remote(3)}}}),
                ));
            }
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let (api, mut requests) = anilist::mock_api_gated(responses, Some(gate.clone())).await;
            let state = state(api, Db::open(Path::new(":memory:")).unwrap());
            seed_competing_title(&state);
            if fail_ack {
                fail_pending_acknowledgement(&state);
            }

            let mut events = state.events.subscribe();
            let saving =
                crate::commands::update_entry(1, Some("PAUSED".into()), None, None, None, &state);
            let cached_read = async {
                requests.recv().await.unwrap();
                let entries = crate::commands::local_entries(&state).await.unwrap();
                assert_eq!(
                    entries.iter().find(|e| e.media_id == 1).unwrap().status,
                    "PAUSED"
                );
                assert_title_winner(&state, 2);
                gate.add_permits(1);
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(saving, cached_read)
            })
            .await
            .unwrap();
            if fail_ack {
                let error = result.unwrap_err();
                assert!(error.contains("fixture acknowledgement failure"), "{error}");
                let retained = &state.db.pending(7).unwrap()[0];
                if accepted {
                    assert!(retained.needs_cleanup_only());
                } else {
                    assert_eq!(retained.patch.status.as_deref(), Some("PAUSED"));
                    assert!(retained.conflict);
                }
                let notified = std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
                    matches!(event.kind, crate::EventKind::PendingChanged(Some(ref ids)) if ids == &[1])
                });
                assert!(notified, "accepted={accepted}");
                if !accepted {
                    assert_eq!(state.db.get_entry(1).unwrap().unwrap().status, "PAUSED");
                    assert_title_winner(&state, 2);
                    flush_background(&state).await.unwrap();
                    assert!(requests.try_recv().is_err());
                    state
                        .db
                        .0
                        .lock()
                        .execute_batch("DROP TRIGGER fail_pending_ack")
                        .unwrap();
                    gate.add_permits(1);
                    resolve_pending_change(1, false, &state).await.unwrap();
                    assert!(state.db.pending(7).unwrap().is_empty());
                }
            } else if accepted {
                assert_eq!(result.unwrap().status, "PAUSED");
                assert!(state.db.pending(7).unwrap().is_empty());
            } else {
                let error = result.unwrap_err();
                assert!(error.contains("Invalid status"), "{error}");
                assert!(state.db.pending(7).unwrap().is_empty());
            }
            let status = if accepted { "PAUSED" } else { "CURRENT" };
            assert_eq!(state.db.get_entry(1).unwrap().unwrap().status, status);
            assert_title_winner(&state, if accepted { 2 } else { 1 });
        }
    }

    fn assert_session_expired(
        state: &AppState,
        events: &mut tokio::sync::broadcast::Receiver<crate::Event>,
    ) {
        assert!(!state.anilist.lock().has_token());
        assert!(state.db.get_setting("anilist_token").unwrap().is_none());
        assert!(state.db.get_entry(1).unwrap().is_none());
        assert!(state.matchers.lock().is_empty());
        let expired: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter(|event| matches!(event.kind, crate::EventKind::AuthExpired))
            .collect();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].account_id, Some(7));
        assert!(state.event_is_current(&expired[0]));
    }

    fn invalid_token() -> (u16, serde_json::Value) {
        (
            401,
            json!({"errors":[{"message":"Invalid token","status":401}]}),
        )
    }

    #[tokio::test]
    async fn foreground_rejection_expires_session_even_if_rollback_fails() {
        for fault in ["INSERT ON list_entry", "DELETE ON pending_change"] {
            let (api, _requests) = anilist::mock_api(vec![invalid_token()]).await;
            let state = state(api, Db::open(Path::new(":memory:")).unwrap());
            seed(&state);
            state.refresh_matchers();
            let mut events = state.events.subscribe();
            state
                .db
                .0
                .lock()
                .execute_batch(&format!(
                    "CREATE TEMP TRIGGER fail_rollback BEFORE {fault}
                 BEGIN SELECT RAISE(ABORT, 'fixture rollback failure'); END;"
                ))
                .unwrap();

            let error =
                crate::commands::update_entry(1, Some("PAUSED".into()), None, None, None, &state)
                    .await
                    .unwrap_err();
            assert_session_expired(&state, &mut events);
            if fault == "INSERT ON list_entry" {
                assert!(error.contains("expired"), "{error}");
                assert!(state.db.pending(7).unwrap().is_empty());
            } else {
                assert!(error.contains("fixture rollback failure"), "{error}");
                let retained = &state.db.pending(7).unwrap()[0];
                assert_eq!(retained.patch.status.as_deref(), Some("PAUSED"));
                assert!(retained.conflict);
            }
        }
    }

    fn fail_pending_acknowledgement(state: &AppState) {
        state
            .db
            .0
            .lock()
            .execute_batch(
                "CREATE TRIGGER fail_pending_ack BEFORE DELETE ON pending_change
             BEGIN SELECT RAISE(FAIL, 'fixture acknowledgement failure'); END;",
            )
            .unwrap();
    }

    #[tokio::test]
    async fn removed_media_keeps_pending_evidence_until_it_can_be_discarded() {
        let missing = json!({"errors":[{"message":"Not Found"}]});
        let (api, _) = anilist::mock_api(vec![(404, missing)]).await;
        let state = state(api, Db::open(Path::new(":memory:")).unwrap());
        seed(&state);
        stage(
            &state,
            1,
            Patch {
                progress: Some(4),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(flush_unlocked(&state).await.is_err());
        assert!(state.db.pending(7).unwrap()[0].missing_media);
        assert_eq!(state.db.pending(7).unwrap()[0].patch.progress, Some(4));
        overlay(&state).unwrap();
        assert!(state.db.get_entry(1).unwrap().is_none());
        resolve_pending_inner(1, false, &state).await.unwrap();
        assert!(state.db.pending(7).unwrap().is_empty());
        overlay(&state).unwrap();
        assert!(state.db.get_entry(1).unwrap().is_none());
    }

    #[tokio::test]
    async fn commit_missing_media_falls_back_to_put_pending_when_list_entry_delete_fails() {
        let preflight = json!({"data":{"Media":{"id":1,"episodes":12,"mediaListEntry":null}}});
        let (api, _) = anilist::mock_api(vec![
            (200, preflight),
            (404, json!({"errors":[{"message":"Not Found"}]})),
        ])
        .await;
        let app = Arc::new(state(api, Db::open(Path::new(":memory:")).unwrap()));
        seed(&app);
        app.db.delete_entry(1).unwrap();
        app.db
            .upsert_entry(&ListEntry {
                id: None,
                media_id: 1,
                status: "CURRENT".into(),
                progress: 1,
                queued_creation: Some("create-1".into()),
                ..Default::default()
            })
            .unwrap();
        app.db
            .put_pending(
                7,
                &Pending {
                    media_id: 1,
                    deleting: false,
                    deletion_id: None,
                    base: None,
                    playback: false,
                    base_score_format: None,
                    rejected_progress: None,
                    retry_error: None,
                    rejected_total: None,
                    patch: Patch {
                        status: Some("CURRENT".into()),
                        progress: Some(1),
                        creation_key: Some("create-1".into()),
                        ..Default::default()
                    },
                    score_format: None,
                    conflict: false,
                    missing_media: false,
                    error: None,
                },
            )
            .unwrap();
        app.emit(crate::EventKind::TrackingPrompt(crate::TrackingPrompt {
            media_id: 1,
            episode: 2,
            title: "Test show".into(),
            raw_title: "Test show - 02".into(),
            progress: 1,
        }));
        assert!(app.retained_tracking_prompt().is_some());
        app.db
            .0
            .lock()
            .execute_batch(
                "CREATE TEMP TRIGGER fail_entry_delete BEFORE DELETE ON list_entry
                 BEGIN SELECT RAISE(ABORT, 'list_entry delete failed'); END;",
            )
            .unwrap();
        let mut events = app.events.subscribe();

        let err = match flush_from(&app, app.origin()).await.unwrap_err() {
            EntryFlushError::Entry(msg) | EntryFlushError::Batch(msg) => msg,
        };
        assert!(err.contains("list_entry delete failed"), "{err}");

        let pending = app.db.pending_change(7, 1).unwrap().unwrap();
        assert!(pending.missing_media);
        assert!(pending.conflict);
        assert!(app.retained_tracking_prompt().is_none());
        let notified = std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
            matches!(
                event.kind,
                crate::EventKind::PendingChanged(Some(ref ids)) if ids == &[1]
            )
        });
        assert!(
            notified,
            "PendingChanged must be emitted after fallback put_pending"
        );
    }
}
