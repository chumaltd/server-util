use std::collections::HashSet;

use mail_send::{
    mail_builder::{MessageBuilder, headers::address::Address as HeaderAddress},
    smtp::message::{Address as EnvelopeAddress, Message as SmtpMessage},
};

use crate::SmtpError;

/// Outgoing email message built by callers and rendered inside `smtp-pool`.
#[derive(Debug, Clone, Default)]
pub struct Mail {
    pub(crate) from: Option<String>,
    pub(crate) to: Vec<String>,
    pub(crate) cc: Vec<String>,
    pub(crate) bcc: Vec<String>,
    pub(crate) subject: String,
    pub(crate) text: Option<String>,
    pub(crate) html: Option<String>,
}

impl Mail {
    /// Start building an email with the given `Subject` header.
    pub fn new(subject: impl Into<String>) -> Self {
        Self {
            subject: subject.into(),
            ..Self::default()
        }
    }

    /// Override the `From` address (defaults to `mail.from` from configuration).
    pub fn from(mut self, addr: impl Into<String>) -> Self {
        self.from = Some(addr.into());
        self
    }

    /// Add a `To` recipient (`"addr@example.com"` or `"Display Name <addr@example.com>"`).
    pub fn to(mut self, addr: impl Into<String>) -> Self {
        self.to.push(addr.into());
        self
    }

    /// Add multiple `To` recipients.
    pub fn extend_to<I, S>(mut self, addrs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.to.extend(addrs.into_iter().map(Into::into));
        self
    }

    /// Add a `Cc` recipient.
    pub fn cc(mut self, addr: impl Into<String>) -> Self {
        self.cc.push(addr.into());
        self
    }

    /// Add multiple `Cc` recipients.
    pub fn extend_cc<I, S>(mut self, addrs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.cc.extend(addrs.into_iter().map(Into::into));
        self
    }

    /// Add a `Bcc` recipient (included in SMTP `RCPT TO`, omitted from message headers).
    pub fn bcc(mut self, addr: impl Into<String>) -> Self {
        self.bcc.push(addr.into());
        self
    }

    /// Add multiple `Bcc` recipients (included in SMTP `RCPT TO`, omitted from message headers).
    pub fn extend_bcc<I, S>(mut self, addrs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.bcc.extend(addrs.into_iter().map(Into::into));
        self
    }

    /// Set the `text/plain` body.
    pub fn text(mut self, body: impl Into<String>) -> Self {
        self.text = Some(body.into());
        self
    }

    /// Set the `text/html` body.
    pub fn html(mut self, body: impl Into<String>) -> Self {
        self.html = Some(body.into());
        self
    }

    pub(crate) fn into_smtp_message(
        self,
        default_from: &str,
    ) -> Result<SmtpMessage<'static>, SmtpError> {
        let from_raw = self.from.as_deref().unwrap_or(default_from);
        let from = parse_mailbox(from_raw, "from")?;

        let mut to_addrs = Vec::with_capacity(self.to.len());
        for raw in &self.to {
            to_addrs.push(parse_mailbox(raw, "to")?);
        }

        let mut cc_addrs = Vec::with_capacity(self.cc.len());
        for raw in &self.cc {
            cc_addrs.push(parse_mailbox(raw, "cc")?);
        }

        let mut bcc_addrs = Vec::with_capacity(self.bcc.len());
        for raw in &self.bcc {
            bcc_addrs.push(parse_mailbox(raw, "bcc")?);
        }

        if self.subject.contains(['\r', '\n']) {
            return Err(SmtpError::InvalidMessage(
                "subject must not contain CR or LF".into(),
            ));
        }

        let mut rcpt_seen = HashSet::new();
        let mut rcpt_to = Vec::new();
        for mailbox in to_addrs
            .iter()
            .chain(cc_addrs.iter())
            .chain(bcc_addrs.iter())
        {
            if rcpt_seen.insert(mailbox.email.clone()) {
                rcpt_to.push(EnvelopeAddress::from(mailbox.email.clone()));
            }
        }
        if rcpt_to.is_empty() {
            return Err(SmtpError::InvalidMessage(
                "at least one recipient is required".into(),
            ));
        }

        let mut builder = MessageBuilder::new()
            .from(from.to_header_address())
            .subject(self.subject);

        if !to_addrs.is_empty() {
            builder = builder.to(to_header_list(&to_addrs));
        }
        if !cc_addrs.is_empty() {
            builder = builder.cc(to_header_list(&cc_addrs));
        }
        // Intentionally do NOT add a `Bcc` header to MessageBuilder so BCC recipients
        // are delivered via SMTP `RCPT TO` without leaking them in RFC 5322 headers.

        match (self.text, self.html) {
            (Some(text), Some(html)) => {
                builder = builder.text_body(text).html_body(html);
            }
            (Some(text), None) => {
                builder = builder.text_body(text);
            }
            (None, Some(html)) => {
                builder = builder.html_body(html);
            }
            (None, None) => {
                return Err(SmtpError::InvalidMessage(
                    "email body (text or html) is required".into(),
                ));
            }
        }

        let body = builder.write_to_vec().map_err(|error| {
            SmtpError::InvalidMessage(format!("failed to render email: {error}"))
        })?;

        Ok(SmtpMessage {
            mail_from: EnvelopeAddress::from(from.email),
            rcpt_to,
            body: body.into(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Mailbox {
    name: Option<String>,
    email: String,
}

impl Mailbox {
    fn to_header_address(&self) -> HeaderAddress<'static> {
        HeaderAddress::new_address(self.name.clone(), self.email.clone())
    }
}

fn to_header_list(mailboxes: &[Mailbox]) -> HeaderAddress<'static> {
    if mailboxes.len() == 1 {
        mailboxes[0].to_header_address()
    } else {
        HeaderAddress::new_list(mailboxes.iter().map(Mailbox::to_header_address).collect())
    }
}

fn parse_mailbox(raw: &str, field: &str) -> Result<Mailbox, SmtpError> {
    if raw.contains(['\r', '\n']) {
        return Err(SmtpError::InvalidMessage(format!(
            "{field} address must not contain CR or LF"
        )));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SmtpError::InvalidMessage(format!(
            "{field} address must not be empty"
        )));
    }

    let (name, email) = if let Some(without_close) = trimmed.strip_suffix('>') {
        let Some((display, addr)) = without_close.rsplit_once('<') else {
            return Err(SmtpError::InvalidMessage(format!(
                "invalid {field} address: {raw}"
            )));
        };
        let display = display.trim();
        let display = display
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(display)
            .trim();
        let name = (!display.is_empty()).then(|| display.to_owned());
        (name, addr.trim())
    } else {
        (None, trimmed)
    };

    if !is_valid_addr_spec(email) {
        return Err(SmtpError::InvalidMessage(format!(
            "invalid {field} address: {raw}"
        )));
    }

    Ok(Mailbox {
        name,
        email: email.to_owned(),
    })
}

fn is_valid_addr_spec(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && !email
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '<' | '>'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bare_and_named_mailboxes() {
        assert_eq!(
            parse_mailbox("user@example.com", "to").unwrap(),
            Mailbox {
                name: None,
                email: "user@example.com".into(),
            }
        );
        assert_eq!(
            parse_mailbox("Example Admin <admin@example.com>", "from").unwrap(),
            Mailbox {
                name: Some("Example Admin".into()),
                email: "admin@example.com".into(),
            }
        );
        assert_eq!(
            parse_mailbox("\"Quoted Name\" <admin@example.com>", "from").unwrap(),
            Mailbox {
                name: Some("Quoted Name".into()),
                email: "admin@example.com".into(),
            }
        );
        assert!(parse_mailbox("", "to").is_err());
        assert!(parse_mailbox("not-an-email", "to").is_err());
        assert!(parse_mailbox("a@example.com\r\nBcc: evil@example.com", "to").is_err());
    }

    #[test]
    fn renders_multiple_recipients_deduplicates_rcpt_to_and_hides_bcc() {
        let msg = Mail::new("Test Subject")
            .to("first@example.com")
            .extend_to(["second@example.com", "shared@example.com"])
            .cc("cc1@example.com")
            .extend_cc(["shared@example.com"])
            .bcc("hidden1@example.com")
            .extend_bcc(["hidden2@example.com", "shared@example.com"])
            .text("plain body")
            .html("<p>html body</p>")
            .into_smtp_message("Sender <sender@example.com>")
            .unwrap();

        assert_eq!(msg.mail_from.email, "sender@example.com");
        assert_eq!(msg.rcpt_to.len(), 6);
        let rcpts: HashSet<&str> = msg.rcpt_to.iter().map(|a| a.email.as_ref()).collect();
        assert_eq!(
            rcpts,
            HashSet::from([
                "first@example.com",
                "second@example.com",
                "shared@example.com",
                "cc1@example.com",
                "hidden1@example.com",
                "hidden2@example.com",
            ])
        );

        let raw = String::from_utf8(msg.body.into_owned()).unwrap();
        assert!(
            raw.contains("From: \"Sender\" <sender@example.com>")
                || raw.contains("From: Sender <sender@example.com>"),
            "unexpected From header in:\n{raw}"
        );
        assert!(raw.contains("first@example.com"));
        assert!(raw.contains("second@example.com"));
        assert!(raw.contains("cc1@example.com"));
        assert!(!raw.contains("Bcc:"));
        assert!(!raw.contains("hidden1@example.com"));
        assert!(!raw.contains("hidden2@example.com"));
        assert!(raw.contains("multipart/alternative"));
    }
}
