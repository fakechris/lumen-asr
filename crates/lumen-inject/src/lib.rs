//! Text injection orchestration.
//!
//! Product default: **paste-first** with clipboard restore, then type, then AX.
//! Platform backends implement [`TextInjectorBackend`].

use async_trait::async_trait;
use lumen_core::InsertStrategy;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum InjectError {
    #[error("secure input field")]
    SecureField,
    #[error("clipboard ownership changed before paste")]
    ClipboardChanged,
    #[error("all strategies failed: {0}")]
    AllFailed(String),
    #[error("not supported: {0}")]
    NotSupported(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("partial input delivered: {0}")]
    PartialInput(String),
    /// The paste was sent but the focused field verifiably did not change,
    /// even after a retry. The backend left the text on the clipboard so the
    /// user can paste it by hand; trying another strategy now could insert
    /// the text twice if the field updates late.
    #[error("paste did not land: {0}")]
    NotLanded(String),
    #[error("{0}")]
    Other(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InjectMode {
    /// Paste first (default product behavior), then type, then AX.
    Auto,
    Paste,
    Ax,
    Type,
    /// Do not inject; caller should leave text on clipboard / UI only.
    CopyOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InsertPolicy {
    pub mode: InjectMode,
    pub preserve_clipboard: bool,
    /// When mode is Auto, try paste before AX. Default true.
    pub paste_first: bool,
}

impl Default for InsertPolicy {
    fn default() -> Self {
        Self {
            mode: InjectMode::Auto,
            preserve_clipboard: true,
            // Prefer clipboard paste; field retained for explicit type-first compatibility.
            paste_first: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InsertOutcome {
    pub strategy: InsertStrategy,
    /// Exact observed replacement and caret, not merely posted input.
    #[serde(default)]
    pub confirmed: bool,
    pub restored_clipboard: bool,
    /// The paste verifiably did not reach the focused field; the text was
    /// left on the clipboard instead (`strategy` is then `CopyOnly`).
    #[serde(default)]
    pub paste_not_landed: bool,
}

#[derive(Default)]
pub struct PasteReceipt {
    pub confirmed: bool,
    pub restored: bool,
}

/// Platform-specific insert primitives.
#[async_trait]
pub trait TextInjectorBackend: Send + Sync {
    async fn paste_with_restore(&self, text: &str, preserve: bool) -> Result<(), InjectError>;
    async fn paste_receipt(&self, text: &str, preserve: bool) -> Result<PasteReceipt, InjectError> {
        self.paste_with_restore(text, preserve).await?;
        Ok(PasteReceipt {
            confirmed: false,
            restored: preserve,
        })
    }
    async fn ax_insert(&self, text: &str) -> Result<(), InjectError>;
    async fn type_unicode(&self, text: &str) -> Result<(), InjectError>;
    async fn copy_only(&self, text: &str) -> Result<(), InjectError>;
}

/// High-level injector used by the session orchestrator.
pub struct TextInjector<B: TextInjectorBackend> {
    backend: B,
    policy: InsertPolicy,
}

impl<B: TextInjectorBackend> TextInjector<B> {
    pub fn new(backend: B, policy: InsertPolicy) -> Self {
        Self { backend, policy }
    }

    pub fn policy(&self) -> &InsertPolicy {
        &self.policy
    }

    pub async fn insert(&self, text: &str) -> Result<InsertOutcome, InjectError> {
        if text.is_empty() {
            return Ok(InsertOutcome {
                strategy: InsertStrategy::None,
                confirmed: false,
                restored_clipboard: false,
                paste_not_landed: false,
            });
        }

        let result = match self.policy.mode {
            InjectMode::CopyOnly => {
                self.backend.copy_only(text).await?;
                Ok(InsertOutcome {
                    strategy: InsertStrategy::CopyOnly,
                    confirmed: false,
                    restored_clipboard: false,
                    paste_not_landed: false,
                })
            }
            InjectMode::Paste => self.try_paste(text).await,
            InjectMode::Ax => self.try_ax(text).await,
            InjectMode::Type => self.try_type(text).await,
            InjectMode::Auto => self.try_auto(text).await,
        };
        // Return a terminal no-write receipt so callers won't copy on error.
        match result {
            Err(InjectError::SecureField) => Ok(InsertOutcome {
                strategy: InsertStrategy::None,
                confirmed: false,
                restored_clipboard: false,
                paste_not_landed: false,
            }),
            other => other,
        }
    }

    async fn try_auto(&self, text: &str) -> Result<InsertOutcome, InjectError> {
        // paste_first=true (default): clipboard ⌘V first (most reliable for terminals).
        // paste_first=false: type unicode first, then paste.
        let sequence: Vec<InsertStrategy> = if self.policy.paste_first {
            vec![
                InsertStrategy::Paste,
                InsertStrategy::Type,
                InsertStrategy::Ax,
            ]
        } else {
            vec![
                InsertStrategy::Type,
                InsertStrategy::Paste,
                InsertStrategy::Ax,
            ]
        };

        let mut errors = Vec::new();
        for strategy in sequence {
            let result = match strategy {
                InsertStrategy::Paste => self.try_paste(text).await,
                InsertStrategy::Ax => self.try_ax(text).await,
                InsertStrategy::Type => self.try_type(text).await,
                _ => continue,
            };
            match result {
                Ok(o) => return Ok(o),
                Err(error @ (InjectError::PartialInput(_) | InjectError::SecureField)) => {
                    return Err(error)
                }
                Err(e) => {
                    tracing::warn!(?strategy, error = %e, "inject strategy failed");
                    errors.push(format!("{strategy:?}: {e}"));
                }
            }
        }

        Err(InjectError::AllFailed(errors.join("; ")))
    }

    async fn try_paste(&self, text: &str) -> Result<InsertOutcome, InjectError> {
        match self
            .backend
            .paste_receipt(text, self.policy.preserve_clipboard)
            .await
        {
            Ok(receipt) => Ok(InsertOutcome {
                strategy: InsertStrategy::Paste,
                confirmed: receipt.confirmed,
                restored_clipboard: receipt.restored,
                paste_not_landed: false,
            }),
            // A newer clipboard write belongs to the user. Neither paste it
            // nor overwrite it through an automatic copy fallback.
            Err(InjectError::ClipboardChanged) => Ok(InsertOutcome {
                strategy: InsertStrategy::None,
                confirmed: false,
                restored_clipboard: false,
                paste_not_landed: false,
            }),
            Err(InjectError::NotLanded(reason)) => {
                tracing::warn!(%reason, "paste did not land; text left on the clipboard");
                Ok(InsertOutcome {
                    strategy: InsertStrategy::CopyOnly,
                    confirmed: false,
                    restored_clipboard: false,
                    paste_not_landed: true,
                })
            }
            Err(error) => Err(error),
        }
    }

    async fn try_ax(&self, text: &str) -> Result<InsertOutcome, InjectError> {
        self.backend.ax_insert(text).await?;
        Ok(InsertOutcome {
            strategy: InsertStrategy::Ax,
            confirmed: false,
            restored_clipboard: false,
            paste_not_landed: false,
        })
    }

    async fn try_type(&self, text: &str) -> Result<InsertOutcome, InjectError> {
        self.backend.type_unicode(text).await?;
        Ok(InsertOutcome {
            strategy: InsertStrategy::Type,
            confirmed: false,
            restored_clipboard: false,
            paste_not_landed: false,
        })
    }
}

/// Stub backend for unit tests / non-mac CI.
#[derive(Default)]
pub struct StubInjectorBackend {
    pub fail_paste: bool,
    pub fail_ax: bool,
    pub fail_type: bool,
}

#[async_trait]
impl TextInjectorBackend for StubInjectorBackend {
    async fn paste_with_restore(&self, _text: &str, _preserve: bool) -> Result<(), InjectError> {
        if self.fail_paste {
            Err(InjectError::Other("paste failed".into()))
        } else {
            Ok(())
        }
    }

    async fn ax_insert(&self, _text: &str) -> Result<(), InjectError> {
        if self.fail_ax {
            Err(InjectError::Other("ax failed".into()))
        } else {
            Ok(())
        }
    }

    async fn type_unicode(&self, _text: &str) -> Result<(), InjectError> {
        if self.fail_type {
            Err(InjectError::Other("type failed".into()))
        } else {
            Ok(())
        }
    }

    async fn copy_only(&self, _text: &str) -> Result<(), InjectError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SecureBackend(bool);

    #[async_trait]
    impl TextInjectorBackend for SecureBackend {
        async fn paste_with_restore(&self, _: &str, _: bool) -> Result<(), InjectError> {
            assert!(self.0);
            Err(InjectError::SecureField)
        }
        async fn type_unicode(&self, _: &str) -> Result<(), InjectError> {
            assert!(!self.0);
            Err(InjectError::SecureField)
        }
        async fn ax_insert(&self, _: &str) -> Result<(), InjectError> {
            panic!("secure field must stop fallback")
        }
        async fn copy_only(&self, _: &str) -> Result<(), InjectError> {
            panic!("secure field must stop fallback")
        }
    }

    #[tokio::test]
    async fn secure_field_stops_both_auto_sequences_without_copying() {
        for paste_first in [true, false] {
            let policy = InsertPolicy {
                paste_first,
                ..InsertPolicy::default()
            };
            let result = TextInjector::new(SecureBackend(paste_first), policy)
                .insert("hi")
                .await
                .unwrap();
            assert_eq!(result.strategy, InsertStrategy::None);
            assert!(!result.paste_not_landed);
        }
    }

    struct PartialPasteBackend;

    #[async_trait]
    impl TextInjectorBackend for PartialPasteBackend {
        async fn paste_with_restore(
            &self,
            _text: &str,
            _preserve: bool,
        ) -> Result<(), InjectError> {
            Err(InjectError::PartialInput("two events accepted".into()))
        }

        async fn ax_insert(&self, _text: &str) -> Result<(), InjectError> {
            panic!("partial input must stop fallback")
        }

        async fn type_unicode(&self, _text: &str) -> Result<(), InjectError> {
            panic!("partial input must stop fallback")
        }

        async fn copy_only(&self, _text: &str) -> Result<(), InjectError> {
            Ok(())
        }
    }

    struct NotLandedPasteBackend {
        lost_clipboard: bool,
    }

    #[async_trait]
    impl TextInjectorBackend for NotLandedPasteBackend {
        async fn paste_with_restore(
            &self,
            _text: &str,
            _preserve: bool,
        ) -> Result<(), InjectError> {
            if self.lost_clipboard {
                return Err(InjectError::ClipboardChanged);
            }
            Err(InjectError::NotLanded("field unchanged after retry".into()))
        }

        async fn ax_insert(&self, _text: &str) -> Result<(), InjectError> {
            panic!("a paste that did not land must not fall back")
        }

        async fn type_unicode(&self, _text: &str) -> Result<(), InjectError> {
            panic!("a paste that did not land must not fall back")
        }

        async fn copy_only(&self, _text: &str) -> Result<(), InjectError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn clipboard_replaced_during_paste_stops_without_typing_or_copying() {
        let inj = TextInjector::new(
            NotLandedPasteBackend {
                lost_clipboard: true,
            },
            InsertPolicy::default(),
        );
        let out = inj.insert("text").await.unwrap();
        assert_eq!(out.strategy, InsertStrategy::None);
        assert!(!out.restored_clipboard && !out.paste_not_landed);
    }

    #[tokio::test]
    async fn paste_that_did_not_land_reports_clipboard_copy_without_fallback() {
        for mode in [InjectMode::Auto, InjectMode::Paste] {
            let inj = TextInjector::new(
                NotLandedPasteBackend {
                    lost_clipboard: false,
                },
                InsertPolicy {
                    mode,
                    ..InsertPolicy::default()
                },
            );
            let o = inj.insert("hi").await.unwrap();
            assert_eq!(o.strategy, InsertStrategy::CopyOnly);
            assert!(o.paste_not_landed);
            assert!(!o.restored_clipboard);
        }
    }

    #[tokio::test]
    async fn auto_paste_first_succeeds_by_default() {
        let inj = TextInjector::new(StubInjectorBackend::default(), InsertPolicy::default());
        let o = inj.insert("hi").await.unwrap();
        assert_eq!(o.strategy, InsertStrategy::Paste);
        assert!(o.restored_clipboard);
        assert!(!o.paste_not_landed);
    }

    #[tokio::test]
    async fn auto_type_first_succeeds_when_configured() {
        let inj = TextInjector::new(
            StubInjectorBackend::default(),
            InsertPolicy {
                mode: InjectMode::Auto,
                preserve_clipboard: true,
                paste_first: false,
            },
        );
        let o = inj.insert("hi").await.unwrap();
        assert_eq!(o.strategy, InsertStrategy::Type);
        assert!(!o.restored_clipboard);
    }

    #[tokio::test]
    async fn auto_paste_first_falls_back_to_type_then_ax() {
        let inj = TextInjector::new(
            StubInjectorBackend {
                fail_paste: true,
                fail_type: false,
                fail_ax: true,
            },
            InsertPolicy::default(),
        );
        let o = inj.insert("hi").await.unwrap();
        assert_eq!(o.strategy, InsertStrategy::Type);

        let inj = TextInjector::new(
            StubInjectorBackend {
                fail_paste: true,
                fail_type: true,
                fail_ax: false,
            },
            InsertPolicy::default(),
        );
        let o = inj.insert("hi").await.unwrap();
        assert_eq!(o.strategy, InsertStrategy::Ax);
    }

    #[tokio::test]
    async fn auto_does_not_fallback_after_partial_input() {
        let inj = TextInjector::new(PartialPasteBackend, InsertPolicy::default());
        let error = inj.insert("hi").await.unwrap_err();
        assert!(matches!(error, InjectError::PartialInput(_)));
    }

    #[tokio::test]
    async fn auto_type_first_falls_back_to_paste() {
        let inj = TextInjector::new(
            StubInjectorBackend {
                fail_paste: false,
                fail_type: true,
                fail_ax: true,
            },
            InsertPolicy {
                mode: InjectMode::Auto,
                preserve_clipboard: true,
                paste_first: false,
            },
        );
        let o = inj.insert("hi").await.unwrap();
        assert_eq!(o.strategy, InsertStrategy::Paste);
    }

    #[tokio::test]
    async fn auto_reports_all_failures_in_attempt_order() {
        let inj = TextInjector::new(
            StubInjectorBackend {
                fail_paste: true,
                fail_type: true,
                fail_ax: true,
            },
            InsertPolicy::default(),
        );
        let error = inj.insert("hi").await.unwrap_err().to_string();
        assert_eq!(
            error,
            "all strategies failed: Paste: paste failed; Type: type failed; Ax: ax failed"
        );
    }

    #[tokio::test]
    async fn empty_text_is_a_noop() {
        let inj = TextInjector::new(
            StubInjectorBackend {
                fail_paste: true,
                fail_type: true,
                fail_ax: true,
            },
            InsertPolicy::default(),
        );
        let outcome = inj.insert("").await.unwrap();
        assert_eq!(outcome.strategy, InsertStrategy::None);
        assert!(!outcome.restored_clipboard);
    }
}
