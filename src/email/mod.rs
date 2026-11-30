//! Product email: sign-in links, invitations, account notices, and the
//! sender behind `crate::notifier`'s alert mail and status-page subscriber
//! updates. Provider is pluggable per the top-level `[email]` config table.

pub mod compose;
pub mod gate;
pub mod log_only;
pub mod memory;
pub mod resend;
pub mod smtp;
pub mod svix;
pub mod templates;
pub mod trait_def;

use std::sync::Arc;

use crate::config::{EmailProvider, TransactionalEmailConfig};
use crate::http_outbound::build_single_use_outbound_client;
use crate::security::SsrfGuard;

pub use gate::{GatedEmailSender, SendGate};
pub use log_only::LogOnlyEmailSender;
pub(crate) use log_only::mask_email;
pub use memory::InMemoryEmailSender;
pub use resend::ResendEmailSender;
pub use smtp::SmtpEmailSender;
pub use templates::RenderedEmail;
pub use trait_def::{
    BatchFailure, BatchResult, EmailAddress, EmailError, EmailResult, EmailSender, EmailTemplate,
    MAX_BATCH, MessageId, PreparedBatch, SendClass, TransactionalEmail,
};

/// Builds an `EmailSender` from config. Whether the config is complete is
/// the validator's question, asked at boot. Only the HTTP API provider sits
/// behind the send gate, which books its slots in the database at
/// `database_url`.
pub fn build_email_sender(
    config: &TransactionalEmailConfig,
    guard: SsrfGuard,
    database_url: &str,
) -> anyhow::Result<Arc<dyn EmailSender>> {
    Ok(match config.provider {
        EmailProvider::Resend => {
            let resend = Arc::new(ResendEmailSender::new(
                config.resend.api_key.clone(),
                config.from_name.clone(),
                build_single_use_outbound_client(guard),
            ));
            let gate = SendGate::connect_lazy(database_url, config.resend.rate_limit_per_second)?;
            Arc::new(GatedEmailSender::new(resend, gate))
        }
        EmailProvider::Smtp => Arc::new(SmtpEmailSender::new(
            &config.smtp,
            &config.from_address,
            config.from_name.clone(),
        )?),
        EmailProvider::Log => Arc::new(LogOnlyEmailSender::new(config.from_name.clone())),
        EmailProvider::Memory => Arc::new(InMemoryEmailSender::new()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};

    fn sample_invitation() -> TransactionalEmail {
        TransactionalEmail {
            to: EmailAddress::new("alice@example.com", "Alice"),
            from: EmailAddress::new("no-reply@example.invalid", "Uptimepage"),
            template: EmailTemplate::Invitation {
                org_name: "Acme".into(),
                inviter_display: "Bob <bob@acme.test>".into(),
                accept_url: "https://example.test/invitations/accept?token=abc".into(),
                decline_url: "https://example.test/invitations/decline?token=abc".into(),
                expires_at: Utc::now() + Duration::days(7),
            },
        }
    }

    fn sample_magic_link() -> TransactionalEmail {
        TransactionalEmail {
            to: EmailAddress::new("alice@example.com", "Alice"),
            from: EmailAddress::new("no-reply@example.invalid", "Uptimepage"),
            template: EmailTemplate::MagicLink {
                url: "https://example.test/auth/magic-link/verify?token=xyz".into(),
                expires_in_minutes: 15,
                code: "4KP9RT".into(),
                ip_hint: Some("203.0.113.5".into()),
                opens_accounts: false,
            },
        }
    }

    #[test]
    fn invitation_render_includes_action_url_and_org() {
        let email = sample_invitation();
        let rendered = email.template.render("Uptimepage");
        // Named by whoever sent the invitation, so they stay out of the
        // subject. See `templates::invitation`.
        assert!(!rendered.subject.contains("Acme"));
        assert!(!rendered.subject.contains("Bob"));
        assert!(rendered.text_body.contains("Acme"));
        assert!(rendered.text_body.contains("Bob"));
        assert!(
            rendered
                .text_body
                .contains("https://example.test/invitations/accept?token=abc")
        );
        assert!(rendered.text_body.contains("decline"));
        assert!(rendered.html_body.contains("Acme"));
        assert!(rendered.html_body.starts_with("<!doctype html>"));
        // Inviter display name contains '<' and '>'; HTML body must escape both.
        assert!(rendered.html_body.contains("Bob &lt;bob@acme.test&gt;"));
        assert!(!rendered.html_body.contains("<bob@acme.test>"));
    }

    #[test]
    fn magic_link_render_produces_subject_text_and_html() {
        let email = sample_magic_link();
        let rendered = email.template.render("Uptimepage");
        assert!(rendered.subject.contains("Sign in"));
        assert!(
            rendered
                .text_body
                .contains("https://example.test/auth/magic-link/verify?token=xyz")
        );
        assert!(rendered.text_body.contains("15 minutes"));
        assert!(rendered.text_body.contains("203.0.113.5"));
        assert!(rendered.html_body.contains("Sign in"));
    }

    #[test]
    fn primary_url_for_each_template() {
        assert_eq!(
            sample_invitation().template.primary_url().unwrap(),
            "https://example.test/invitations/accept?token=abc",
        );
        assert_eq!(
            sample_magic_link().template.primary_url().unwrap(),
            "https://example.test/auth/magic-link/verify?token=xyz",
        );
    }

    #[tokio::test]
    async fn log_only_sender_emits_tracing_and_returns_id() {
        let sender = LogOnlyEmailSender::new("Uptimepage [TEST]");
        let id = sender
            .send(sample_invitation(), SendClass::Immediate)
            .await
            .expect("log-only send");
        assert!(id.0.starts_with("log-only-"));
    }

    #[tokio::test]
    async fn in_memory_sender_captures_sent_emails() {
        let sender = InMemoryEmailSender::new();
        assert!(sender.is_empty());
        let id1 = sender
            .send(sample_invitation(), SendClass::Immediate)
            .await
            .unwrap();
        let id2 = sender
            .send(sample_magic_link(), SendClass::Immediate)
            .await
            .unwrap();
        assert_eq!(id1.0, "memory-0");
        assert_eq!(id2.0, "memory-1");

        let captured = sender.sent();
        assert_eq!(captured.len(), 2);
        match &captured[0].template {
            EmailTemplate::Invitation { org_name, .. } => assert_eq!(org_name, "Acme"),
            _ => panic!("expected invitation in slot 0"),
        }
        match &captured[1].template {
            EmailTemplate::MagicLink { url, .. } => {
                assert!(url.contains("magic-link/verify"));
            }
            _ => panic!("expected magic link in slot 1"),
        }
    }

    const UNUSED_DB: &str = "postgres://localhost/unused";

    #[test]
    fn factory_log_provider() {
        let cfg = TransactionalEmailConfig {
            provider: EmailProvider::Log,
            ..Default::default()
        };
        let sender = build_email_sender(&cfg, SsrfGuard::strict(), UNUSED_DB).unwrap();
        let _ = format!("{:p}", Arc::as_ptr(&sender));
    }

    #[test]
    fn factory_memory_provider() {
        let cfg = TransactionalEmailConfig {
            provider: EmailProvider::Memory,
            ..Default::default()
        };
        let sender = build_email_sender(&cfg, SsrfGuard::strict(), UNUSED_DB).unwrap();
        let _ = sender;
    }

    #[tokio::test]
    async fn factory_resend_constructs_without_touching_the_database() {
        let cfg = TransactionalEmailConfig {
            provider: EmailProvider::Resend,
            resend: crate::config::ResendConfig {
                api_key: secrecy::SecretString::from("re_test_key".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        let sender = build_email_sender(&cfg, SsrfGuard::strict(), UNUSED_DB).unwrap();
        let _ = sender;
    }

    #[tokio::test]
    async fn factory_smtp_builds_without_connecting() {
        let cfg = TransactionalEmailConfig {
            provider: EmailProvider::Smtp,
            smtp: crate::config::SmtpConfig {
                host: "mail.example.test".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        build_email_sender(&cfg, SsrfGuard::strict(), UNUSED_DB).unwrap();
    }

    #[tokio::test]
    async fn a_resent_batch_key_is_answered_again_without_a_second_mail() {
        let sender = InMemoryEmailSender::new();
        let batch = sender
            .prepare_batch(vec![sample_invitation(), sample_magic_link()], "k1".into())
            .unwrap();
        let first = sender.send_prepared(batch.clone()).await.unwrap();
        let again = sender.send_prepared(batch).await.unwrap();
        assert_eq!(sender.len(), 2);
        let ids = |r: &[EmailResult<MessageId>]| {
            r.iter()
                .map(|m| m.as_ref().unwrap().0.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&first), ids(&again));
        assert!(sender.prepare_batch(Vec::new(), "k2".into()).is_err());
    }
}
