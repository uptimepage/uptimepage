//! A mail as it leaves the app, before any provider's wire format. Every
//! header rule lives here once, so each provider that puts mail on the wire
//! sends the same headers.

use super::templates::single_line;
use super::trait_def::{EmailAddress, TransactionalEmail};

#[derive(Debug, Clone)]
pub struct OutgoingMail {
    pub from: EmailAddress,
    pub to: String,
    pub subject: String,
    pub text: String,
    pub html: String,
    pub reply_to: Option<String>,
    pub headers: Vec<(&'static str, String)>,
}

impl OutgoingMail {
    pub fn compose(email: &TransactionalEmail, site_name: &str) -> Self {
        let rendered = email.template.render(site_name);
        let mut headers = Vec::new();
        // RFC 8058 one-click unsubscribe: the link plus the One-Click marker,
        // which Gmail and Outlook need before they show the button.
        if let Some(url) = email.template.list_unsubscribe_url() {
            headers.push(("List-Unsubscribe", single_line(&format!("<{url}>"))));
            headers.push((
                "List-Unsubscribe-Post",
                "List-Unsubscribe=One-Click".to_string(),
            ));
        }
        for (name, value) in email.template.custom_headers() {
            headers.push((name, single_line(&value)));
        }
        Self {
            from: EmailAddress::new(email.from.address.clone(), single_line(&email.from.name)),
            to: email.to.address.clone(),
            subject: rendered.subject,
            text: rendered.text_body,
            html: rendered.html_body,
            reply_to: email.template.reply_to().map(single_line),
            headers,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Locale;
    use crate::email::EmailTemplate;

    fn mail(template: EmailTemplate) -> TransactionalEmail {
        TransactionalEmail {
            to: EmailAddress::new("reader@example.test", "Reader"),
            from: EmailAddress::new("hello@example.test", "Acme\r\nBcc: x@example.test"),
            template,
        }
    }

    fn support(from_email: &str, topic: &str) -> EmailTemplate {
        EmailTemplate::SupportRequest {
            request_id: "r-1".into(),
            topic: topic.into(),
            message: "help".into(),
            from_email: from_email.into(),
            org_slug: "acme".into(),
            org_id: "o-1".into(),
            plan: "free".into(),
            page_url: None,
            app_version: "1.0.0".into(),
        }
    }

    #[test]
    fn no_header_value_can_start_a_new_header() {
        let out = OutgoingMail::compose(
            &mail(support(
                "jane@acme.test\r\nBcc: y@example.test",
                "bug\nX-Evil: 1",
            )),
            "Uptimepage",
        );
        assert_eq!(out.from.name, "Acme Bcc: x@example.test");
        assert_eq!(
            out.reply_to.as_deref(),
            Some("jane@acme.test Bcc: y@example.test")
        );
        assert!(
            out.headers
                .iter()
                .all(|(_, v)| !v.chars().any(char::is_control)),
            "{:?}",
            out.headers
        );
        assert!(!out.subject.chars().any(char::is_control));
    }

    #[test]
    fn subscriber_mail_carries_the_one_click_unsubscribe_pair() {
        let out = OutgoingMail::compose(
            &mail(EmailTemplate::SubscriberConfirm {
                locale: Locale::En,
                page_name: "Acme".into(),
                confirm_url: "https://acme.test/subscribe/confirm?token=x".into(),
                expires_hours: 24,
                unsubscribe_url: "https://acme.test/subscribe/unsubscribe?s=1&t=2".into(),
            }),
            "Uptimepage",
        );
        assert_eq!(
            out.headers,
            vec![
                (
                    "List-Unsubscribe",
                    "<https://acme.test/subscribe/unsubscribe?s=1&t=2>".to_string()
                ),
                (
                    "List-Unsubscribe-Post",
                    "List-Unsubscribe=One-Click".to_string()
                ),
            ]
        );
        assert_eq!(out.reply_to, None);
        assert_eq!(out.to, "reader@example.test");
    }

    #[test]
    fn support_mail_answers_the_customer_and_carries_its_filter_headers() {
        let out = OutgoingMail::compose(&mail(support("jane@acme.test", "bug")), "Uptimepage");
        assert_eq!(out.reply_to.as_deref(), Some("jane@acme.test"));
        let names: Vec<_> = out.headers.iter().map(|(n, _)| *n).collect();
        assert_eq!(
            names,
            [
                "Uptimepage-Request-Id",
                "Uptimepage-Topic",
                "Uptimepage-Org"
            ]
        );
    }

    #[test]
    fn other_mail_adds_no_headers() {
        let out = OutgoingMail::compose(&mail(EmailTemplate::AccountRestored), "Uptimepage");
        assert!(out.headers.is_empty());
        assert_eq!(out.reply_to, None);
        assert!(out.html.starts_with("<!doctype html>"));
    }
}
