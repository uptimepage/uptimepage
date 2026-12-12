//! Mail through the operator's own server. Each SMTP step is driven here so
//! an answer is read for what it refused: the session, our sender, one
//! recipient or one message. SMTP has no idempotency key, so a batch fails as
//! a whole only while none of its mails can have gone out.

use std::future::Future;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use lettre::message::header::{HeaderName, HeaderValue};
use lettre::message::{Mailbox, MultiPart};
use lettre::transport::smtp::Error as SmtpError;
use lettre::transport::smtp::authentication::{Credentials, DEFAULT_MECHANISMS};
use lettre::transport::smtp::client::{
    AsyncSmtpConnection, Certificate, CertificateStore, TlsParameters,
};
use lettre::transport::smtp::commands::{Data, Mail, Rcpt, Rset};
use lettre::transport::smtp::extension::{ClientId, Extension, MailParameter};
use lettre::transport::smtp::response::{Response, Severity};
use lettre::{Address, Message};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use secrecy::ExposeSecret;
use serde::{Deserialize, Serialize};
use tokio::sync::{AcquireError, Semaphore, SemaphorePermit};
use uuid::Uuid;

use super::compose::OutgoingMail;
use super::trait_def::{
    BatchFailure, BatchResult, EmailError, EmailResult, EmailSender, MessageId, PreparedBatch,
    SendClass, TransactionalEmail, check_batch_size,
};
use crate::config::{SmtpConfig, SmtpSecurity};

/// Connect, greeting, TLS and login together.
const SESSION_TIMEOUT: Duration = Duration::from_secs(30);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// The reply to a whole message can wait on the server's content scanning,
/// and a mail timed out here may still have been taken: sent again it
/// arrives twice. RFC 5321 allows ten minutes; this covers real scanners
/// without holding a paging permit that long.
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(120);
const QUIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Microsoft 365 takes three sessions at once per mailbox; most servers take
/// more.
const MAX_SESSIONS: usize = 3;
/// Bulk mail never takes the last session, so a sign-in link or an alert
/// does not queue behind a sweep.
const MAX_BULK_SESSIONS: usize = MAX_SESSIONS - 1;
/// How long a mail waits for a free session; past it nothing was sent and the
/// caller is told when to come back.
const IMMEDIATE_SESSION_WAIT: Duration = Duration::from_secs(10);
const BULK_SESSION_WAIT: Duration = Duration::from_secs(30);
/// A person or a page is waiting on an Immediate mail, so it gets the time an
/// HTTP provider would, not every step's own deadline end to end.
const IMMEDIATE_SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// What a server-wide 4xx, or a mail its batch never reached, waits.
const BUSY_RETRY: Duration = Duration::from_secs(30);
/// Marks a stored batch as this sender's, so one stored by another provider
/// is refused instead of sent as garbage.
const BATCH_FORMAT: &str = "smtp2";

enum Security {
    None,
    Starttls(TlsParameters),
    Wrapper(TlsParameters),
}

pub struct SmtpEmailSender {
    host: String,
    port: u16,
    security: Security,
    credentials: Option<Credentials>,
    hello: ClientId,
    site_name: String,
    sessions: Semaphore,
    bulk_sessions: Semaphore,
}

impl SmtpEmailSender {
    pub fn new(
        config: &SmtpConfig,
        from_address: &str,
        site_name: impl Into<String>,
    ) -> anyhow::Result<Self> {
        let host = config.host.trim().to_string();
        let tls = || -> anyhow::Result<TlsParameters> {
            let builder = TlsParameters::builder(host.clone())
                .certificate_store(trusted_roots())
                .dangerous_accept_invalid_certs(config.accept_invalid_certs);
            let ca_file = config.ca_file.trim();
            if ca_file.is_empty() {
                return Ok(builder.build()?);
            }
            builder
                .add_root_certificate(private_ca(ca_file)?)
                .build()
                .with_context(|| format!("email.smtp.ca_file {ca_file}"))
        };
        let security = match config.security {
            SmtpSecurity::Starttls => Security::Starttls(tls()?),
            SmtpSecurity::Tls => Security::Wrapper(tls()?),
            SmtpSecurity::None => Security::None,
        };
        let credentials = config.logs_in().then(|| {
            Credentials::new(
                config.username.trim().to_string(),
                config.password.expose_secret().to_string(),
            )
        });
        Ok(Self {
            port: config.port(),
            host,
            security,
            credentials,
            hello: hello_name(from_address),
            site_name: site_name.into(),
            sessions: Semaphore::new(MAX_SESSIONS),
            bulk_sessions: Semaphore::new(MAX_BULK_SESSIONS),
        })
    }

    async fn open(&self) -> Result<AsyncSmtpConnection, Failure> {
        let wrapper = match &self.security {
            Security::Wrapper(tls) => Some(tls.clone()),
            _ => None,
        };
        let open = async {
            let mut conn = AsyncSmtpConnection::connect_tokio1(
                (self.host.as_str(), self.port),
                Some(SESSION_TIMEOUT),
                &self.hello,
                wrapper,
                None,
            )
            .await?;
            if let Security::Starttls(tls) = &self.security {
                conn.starttls(tls.clone(), &self.hello).await?;
            }
            if let Some(credentials) = &self.credentials {
                conn.auth(DEFAULT_MECHANISMS, credentials).await?;
            }
            Ok(conn)
        };
        step(Stage::Session, SESSION_TIMEOUT, open).await
    }

    /// One mail on an open session.
    async fn transact(
        &self,
        conn: &mut AsyncSmtpConnection,
        wire: &Wire,
    ) -> Result<MessageId, Failure> {
        let message = wire
            .message()
            .map_err(|reason| Failure::mail(EmailError::Rejected(reason)))?;
        let mut params = Vec::new();
        if !wire.from.is_ascii() || !wire.to.is_ascii() {
            if !conn.server_info().supports_feature(Extension::SmtpUtfEight) {
                return Err(Failure::mail(EmailError::Rejected(
                    "the server takes no non-ASCII address".into(),
                )));
            }
            params.push(MailParameter::SmtpUtfEight);
        }
        let envelope = message.envelope();
        let from = envelope.from().cloned();
        step(
            Stage::Sender,
            COMMAND_TIMEOUT,
            conn.command(Mail::new(from, params)),
        )
        .await?;
        let sent = async {
            for to in envelope.to() {
                step(
                    Stage::Recipient,
                    COMMAND_TIMEOUT,
                    conn.command(Rcpt::new(to.clone(), Vec::new())),
                )
                .await?;
            }
            let reply = step(Stage::Message, COMMAND_TIMEOUT, conn.command(Data)).await?;
            expect(&reply, Severity::PositiveIntermediate)?;
            let reply = step(
                Stage::Message,
                MESSAGE_TIMEOUT,
                conn.message(&message.formatted()),
            )
            .await
            .map_err(Failure::after_content)?;
            expect(&reply, Severity::PositiveCompletion)
        }
        .await;
        match sent {
            Ok(()) => Ok(MessageId(wire.id.clone())),
            Err(failure) if failure.halts() => Err(failure),
            Err(failure) => {
                let reset = step(Stage::Session, COMMAND_TIMEOUT, conn.command(Rset)).await;
                Err(match reset {
                    Ok(_) => failure,
                    Err(_) => Failure {
                        scope: Scope::Session,
                        ..failure
                    },
                })
            }
        }
    }

    /// Opens a session on first use and drops it once a failure halts it.
    /// Dropped, not quit: a server that stopped answering would hold QUIT.
    async fn deliver(
        &self,
        session: &mut Option<AsyncSmtpConnection>,
        wire: &Wire,
    ) -> Result<MessageId, Failure> {
        let conn = match session {
            Some(conn) => conn,
            None => session.insert(self.open().await?),
        };
        let result = self.transact(conn, wire).await;
        if result.as_ref().is_err_and(Failure::halts) {
            *session = None;
        }
        result
    }

    /// Nothing is sent when no session frees up in time, so the caller only
    /// waits and tries again.
    async fn session_permit(
        &self,
        class: SendClass,
    ) -> EmailResult<(Option<SemaphorePermit<'_>>, SemaphorePermit<'_>)> {
        let wait = match class {
            SendClass::Immediate => IMMEDIATE_SESSION_WAIT,
            SendClass::Bulk => BULK_SESSION_WAIT,
        };
        let acquire = async {
            let bulk = match class {
                SendClass::Immediate => None,
                SendClass::Bulk => Some(self.bulk_sessions.acquire().await?),
            };
            Ok::<_, AcquireError>((bulk, self.sessions.acquire().await?))
        };
        match tokio::time::timeout(wait, acquire).await {
            Ok(Ok(permits)) => Ok(permits),
            Ok(Err(closed)) => Err(EmailError::Transport(closed.to_string())),
            Err(_) => Err(EmailError::Deferred {
                retry_after: BUSY_RETRY,
            }),
        }
    }

    async fn close(session: Option<AsyncSmtpConnection>) {
        if let Some(mut conn) = session {
            let _ = tokio::time::timeout(QUIT_TIMEOUT, conn.quit()).await;
        }
    }
}

/// Same rule as outbound HTTPS: the platform store, or the bundled Mozilla
/// set when the platform has none.
fn trusted_roots() -> CertificateStore {
    if rustls_native_certs::load_native_certs().certs.is_empty() {
        CertificateStore::WebpkiRoots
    } else {
        CertificateStore::Default
    }
}

/// Read once at boot, so a missing file or one holding no certificate stops
/// the boot instead of failing every send.
fn private_ca(path: &str) -> anyhow::Result<Certificate> {
    let pem = std::fs::read(path).with_context(|| format!("email.smtp.ca_file {path}"))?;
    if !CertificateDer::pem_slice_iter(&pem).any(|cert| cert.is_ok()) {
        anyhow::bail!("email.smtp.ca_file {path} holds no PEM certificate");
    }
    Certificate::from_pem(&pem).with_context(|| format!("email.smtp.ca_file {path}"))
}

/// The machine's name when it is a public domain. A container's is a bare
/// id, and names like `localhost.localdomain`, `box.lan` or a dotted address
/// are refused by servers checking EHLO, so the sender's domain stands in.
fn hello_name(from_address: &str) -> ClientId {
    match ClientId::default() {
        ClientId::Domain(name) if is_public_name(&name) => ClientId::Domain(name),
        other => from_address
            .rsplit_once('@')
            .map_or(other, |(_, domain)| ClientId::Domain(domain.to_string())),
    }
}

fn is_public_name(name: &str) -> bool {
    const PRIVATE: [&str; 6] = [
        "localhost",
        "localdomain",
        "local",
        "lan",
        "internal",
        "home",
    ];
    let last = name.rsplit('.').next().unwrap_or_default();
    name.contains('.')
        && name.parse::<std::net::IpAddr>().is_err()
        && !name.starts_with("localhost")
        && !PRIVATE.iter().any(|p| last.eq_ignore_ascii_case(p))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Connect, greeting, TLS, login, reset.
    Session,
    /// MAIL FROM: the same sender for every mail.
    Sender,
    Recipient,
    /// DATA and the message itself.
    Message,
}

/// Who a failure is about, which decides what the rest of the batch does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// This mail only; the session carries on.
    Mail,
    /// This mail, and it left the session unusable. The rest of the batch
    /// waits for a fresh session.
    Session,
    /// Our login, our sender or the server itself: every mail would meet it.
    Server,
}

#[derive(Debug)]
struct Failure {
    error: EmailError,
    scope: Scope,
    /// The message went out and no answer came back.
    maybe_taken: bool,
}

impl Failure {
    fn new(scope: Scope, error: EmailError) -> Self {
        Self {
            error,
            scope,
            maybe_taken: false,
        }
    }

    fn mail(error: EmailError) -> Self {
        Self::new(Scope::Mail, error)
    }

    fn halts(&self) -> bool {
        self.scope != Scope::Mail
    }

    /// After the whole message was written, only a reply code proves the
    /// server did not take it; a lost or stalled answer ends the session.
    fn after_content(self) -> Self {
        Self {
            maybe_taken: self.scope == Scope::Session,
            ..self
        }
    }
}

impl Stage {
    /// Where a lost connection or a stalled answer lands: before MAIL FROM
    /// nothing is about one mail yet.
    fn broken(self) -> Scope {
        match self {
            Stage::Session | Stage::Sender => Scope::Server,
            Stage::Recipient | Stage::Message => Scope::Session,
        }
    }
}

async fn step<T>(
    stage: Stage,
    limit: Duration,
    fut: impl Future<Output = Result<T, SmtpError>>,
) -> Result<T, Failure> {
    match tokio::time::timeout(limit, fut).await {
        Err(_) => Err(Failure::new(
            stage.broken(),
            EmailError::Transport(format!("no answer within {limit:?}")),
        )),
        Ok(Err(e)) => Err(classify(
            stage,
            e.status().map(u16::from),
            e.is_client() || is_tls_refusal(&e),
            e.to_string(),
        )),
        Ok(Ok(value)) => Ok(value),
    }
}

/// A positive reply of the wrong class answers another command: the
/// session is out of step with the server.
fn expect(reply: &Response, severity: Severity) -> Result<(), Failure> {
    if reply.code().severity == severity {
        return Ok(());
    }
    Err(Failure::new(
        Scope::Session,
        EmailError::Transport(format!("unexpected reply {}", reply.code())),
    ))
}

/// What an answer means for a retry. `local` is a client-side or TLS
/// refusal: this side's setup, so no mail goes out until it is fixed.
fn classify(stage: Stage, code: Option<u16>, local: bool, detail: String) -> Failure {
    let Some(code) = code else {
        let error = if local {
            EmailError::Refused(detail)
        } else {
            EmailError::Transport(detail)
        };
        return Failure::new(stage.broken(), error);
    };
    let busy = |detail| EmailError::RateLimited {
        retry_after: BUSY_RETRY,
        detail,
    };
    let permanent = code >= 500;
    let enhanced = enhanced_code(&detail);
    let ours = matches!(stage, Stage::Session | Stage::Sender)
        // Postfix checks the sender only at RCPT unless told otherwise.
        || matches!(enhanced, Some((1, 7 | 8)));
    match () {
        _ if code == 421 => Failure::new(Scope::Server, busy(detail)),
        _ if ours && permanent => Failure::new(Scope::Server, EmailError::Refused(detail)),
        _ if ours => Failure::new(Scope::Server, busy(detail)),
        _ if !permanent && matches!(enhanced, Some((3, _))) => {
            Failure::new(Scope::Server, busy(detail))
        }
        // Greylisting, a full mailbox: this mail, tried again later.
        _ if !permanent => Failure::mail(EmailError::Transport(detail)),
        _ if names_the_mail(enhanced) => Failure::mail(EmailError::Rejected(detail)),
        // Relaying, policy, or no code at all may be our setup, so the mail
        // waits for a fix instead of being given up.
        _ => Failure::mail(EmailError::Refused(detail)),
    }
}

/// RFC 3463 codes that put a permanent refusal on the recipient or the
/// message itself: a bad or moved mailbox, one that is full or disabled, a
/// message too big, content the server will not take. X.2.0 is left out:
/// Microsoft 365 answers its sending quota with it.
fn names_the_mail(enhanced: Option<(u16, u16)>) -> bool {
    matches!(
        enhanced,
        Some((1, 1 | 2 | 3 | 4 | 6 | 10) | (2, 1..=3) | (3, 4) | (6, _))
    )
}

/// The first RFC 3463 enhanced code in a reply, as (subject, detail).
fn enhanced_code(detail: &str) -> Option<(u16, u16)> {
    detail.split_whitespace().find_map(|token| {
        let token = token.trim_matches(|c: char| !c.is_ascii_digit());
        let mut parts = token.split('.');
        if !matches!(parts.next()?, "4" | "5") {
            return None;
        }
        let subject = parts.next()?.parse().ok()?;
        let item = parts.next()?.parse().ok()?;
        parts.next().is_none().then_some((subject, item))
    })
}

/// A refusal from the TLS layer itself, such as a certificate that does not
/// verify. A reset mid-handshake is the network's, not the setup's.
fn is_tls_refusal(err: &SmtpError) -> bool {
    let mut next: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = next {
        let inner = e
            .downcast_ref::<std::io::Error>()
            .and_then(|io| io.get_ref())
            .map(|inner| inner as &(dyn std::error::Error + 'static));
        if e.is::<rustls::Error>() || inner.is_some_and(|i| i.is::<rustls::Error>()) {
            return true;
        }
        next = e.source();
    }
    false
}

/// What a mail the batch never reached reports: the wait of the mail that
/// stopped it when that was about us or the server, and otherwise a short
/// wait that uses up no attempt, since nothing was tried.
fn untried(halt: &Failure) -> EmailError {
    match &halt.error {
        EmailError::Refused(_) | EmailError::RateLimited { .. } if halt.scope == Scope::Server => {
            halt.error.clone()
        }
        other => EmailError::RateLimited {
            retry_after: BUSY_RETRY,
            detail: format!("not tried after: {other}"),
        },
    }
}

/// One mail as prepared. The message is built at each send, so its Date is
/// the send's; its Message-ID holds while the batch is sent again as it is.
#[derive(Serialize, Deserialize)]
struct Wire {
    id: String,
    from: String,
    from_name: String,
    to: String,
    subject: String,
    text: String,
    html: String,
    reply_to: Option<String>,
    headers: Vec<(String, String)>,
}

impl Wire {
    /// Builds the message once, so a mail that can never go is known when
    /// its batch is prepared.
    fn prepare(mail: OutgoingMail) -> Result<Wire, String> {
        let domain = mail
            .from
            .address
            .parse::<Address>()
            .map_err(|e| format!("sender {}: {e}", mail.from.address))?
            .domain()
            .to_string();
        let wire = Wire {
            id: format!("{}@{domain}", Uuid::now_v7()),
            from: mail.from.address,
            from_name: mail.from.name,
            to: mail.to,
            subject: mail.subject,
            text: mail.text,
            html: mail.html,
            reply_to: mail.reply_to,
            headers: mail
                .headers
                .into_iter()
                .map(|(name, value)| (name.to_string(), value))
                .collect(),
        };
        wire.message()?;
        Ok(wire)
    }

    fn message(&self) -> Result<Message, String> {
        let address =
            |role: &str, s: &str| s.parse::<Address>().map_err(|e| format!("{role} {s}: {e}"));
        let name = (!self.from_name.is_empty()).then(|| self.from_name.clone());
        let mut builder = Message::builder()
            .message_id(Some(format!("<{}>", self.id)))
            .from(Mailbox::new(name, address("sender", &self.from)?))
            .to(Mailbox::new(None, address("recipient", &self.to)?))
            .subject(&self.subject);
        if let Some(reply_to) = &self.reply_to {
            let mailbox = reply_to
                .parse::<Mailbox>()
                .map_err(|e| format!("reply-to {reply_to}: {e}"))?;
            builder = builder.reply_to(mailbox);
        }
        for (name, value) in &self.headers {
            let name = HeaderName::new_from_ascii(name.clone())
                .map_err(|e| format!("header {name}: {e}"))?;
            builder = builder.raw_header(HeaderValue::new(name, value.clone()));
        }
        builder
            .multipart(MultiPart::alternative_plain_html(
                self.text.clone(),
                self.html.clone(),
            ))
            .map_err(|e| e.to_string())
    }
}

/// A mail the server could never take is kept as why, so the rest of its
/// batch still goes out.
#[derive(Serialize, Deserialize)]
struct Batch {
    format: String,
    mails: Vec<Result<Wire, String>>,
}

impl Batch {
    fn decode(body: &[u8]) -> Result<Vec<Result<Wire, String>>, String> {
        let batch: Batch =
            serde_json::from_slice(body).map_err(|e| format!("unreadable batch: {e}"))?;
        if batch.format != BATCH_FORMAT {
            return Err(format!("a batch in format {:?}", batch.format));
        }
        Ok(batch.mails)
    }
}

#[async_trait]
impl EmailSender for SmtpEmailSender {
    async fn send(&self, email: TransactionalEmail, class: SendClass) -> EmailResult<MessageId> {
        let wire = Wire::prepare(OutgoingMail::compose(&email, &self.site_name))
            .map_err(EmailError::Rejected)?;
        let _permits = self.session_permit(class).await?;
        let send = async {
            let mut session = None;
            let result = self.deliver(&mut session, &wire).await;
            Self::close(session).await;
            result.map_err(|failure| failure.error)
        };
        match class {
            SendClass::Bulk => send.await,
            SendClass::Immediate => tokio::time::timeout(IMMEDIATE_SEND_TIMEOUT, send)
                .await
                .unwrap_or_else(|_| {
                    Err(EmailError::Transport(format!(
                        "no answer within {IMMEDIATE_SEND_TIMEOUT:?}"
                    )))
                }),
        }
    }

    fn prepare_batch(
        &self,
        emails: Vec<TransactionalEmail>,
        key: String,
    ) -> EmailResult<PreparedBatch> {
        check_batch_size(emails.len())?;
        let batch = Batch {
            format: BATCH_FORMAT.into(),
            mails: emails
                .iter()
                .map(|e| Wire::prepare(OutgoingMail::compose(e, &self.site_name)))
                .collect(),
        };
        let body = serde_json::to_vec(&batch)
            .map_err(|e| EmailError::Transport(format!("serialize: {e}")))?;
        Ok(PreparedBatch::from_parts(key, body.into(), emails.len()))
    }

    async fn send_prepared(&self, batch: PreparedBatch) -> BatchResult {
        let mails = match Batch::decode(batch.body()) {
            Ok(mails) => mails,
            Err(reason) => {
                return Err(BatchFailure {
                    error: EmailError::Rejected(reason),
                    batch,
                });
            }
        };
        let _permits = match self.session_permit(SendClass::Bulk).await {
            Ok(permits) => permits,
            Err(error) => return Err(BatchFailure { error, batch }),
        };
        let mut session = None;
        let mut results = Vec::with_capacity(mails.len());
        let mut halted: Option<(EmailError, Scope)> = None;
        let mut maybe_taken = false;
        for mail in &mails {
            let result = match (mail, &halted) {
                (Err(reason), _) => Err(EmailError::Rejected(reason.clone())),
                (Ok(_), Some((halt, _))) => Err(halt.clone()),
                (Ok(wire), None) => match self.deliver(&mut session, wire).await {
                    Ok(id) => Ok(id),
                    Err(failure) => {
                        maybe_taken |= failure.maybe_taken;
                        if failure.halts() {
                            halted = Some((untried(&failure), failure.scope));
                        }
                        Err(failure.error)
                    }
                },
            };
            maybe_taken |= result.is_ok();
            results.push(result);
        }
        Self::close(session).await;
        match halted {
            Some((error, Scope::Server)) if !maybe_taken => Err(BatchFailure { error, batch }),
            _ => Ok(results),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use parking_lot::Mutex;
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
    use rustls::pki_types::PrivateKeyDer;
    use secrecy::SecretString;
    use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;
    use crate::domain::Locale;
    use crate::email::{EmailAddress, EmailTemplate};

    /// How the stub server answers; anything not named here gets a 250.
    #[derive(Clone, Copy)]
    struct Script {
        auth: Option<&'static str>,
        mail_from: Option<&'static str>,
        rcpt: Option<(&'static str, &'static str)>,
        hang_up_on_rcpt: Option<&'static str>,
        drop_on_data: Option<usize>,
    }

    const PLAIN: Script = Script {
        auth: None,
        mail_from: None,
        rcpt: None,
        hang_up_on_rcpt: None,
        drop_on_data: None,
    };

    #[derive(Default)]
    struct Received {
        mails: Mutex<Vec<(String, String)>>,
        data_seen: AtomicUsize,
        resets: AtomicUsize,
    }

    async fn stub(script: Script) -> (u16, Arc<Received>) {
        serve(script, None).await
    }

    /// With an acceptor, speaks TLS from the first byte, as on port 465.
    async fn serve(script: Script, tls: Option<TlsAcceptor>) -> (u16, Arc<Received>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Received::default());
        let shared = received.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let received = shared.clone();
                match tls.clone() {
                    None => drop(tokio::spawn(session(socket, script, received))),
                    Some(acceptor) => drop(tokio::spawn(async move {
                        if let Ok(socket) = acceptor.accept(socket).await {
                            session(socket, script, received).await;
                        }
                    })),
                }
            }
        });
        (port, received)
    }

    async fn session<S>(socket: S, script: Script, received: Arc<Received>)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let (read, mut write) = tokio::io::split(socket);
        let mut lines = BufReader::new(read).lines();
        let mut reply = async |line: &str| write.write_all(line.as_bytes()).await.is_ok();
        reply("220 stub ESMTP\r\n").await;
        let mut rcpt = String::new();
        while let Ok(Some(line)) = lines.next_line().await {
            let upper = line.to_ascii_uppercase();
            let answer = if upper.starts_with("EHLO") {
                match script.auth {
                    Some(_) => "250-stub\r\n250 AUTH PLAIN LOGIN\r\n".to_string(),
                    None => "250 stub\r\n".to_string(),
                }
            } else if upper.starts_with("AUTH") {
                format!("{}\r\n", script.auth.unwrap_or("503 5.5.1 no auth"))
            } else if upper.starts_with("MAIL FROM:") {
                format!("{}\r\n", script.mail_from.unwrap_or("250 2.1.0 ok"))
            } else if upper.starts_with("RCPT TO:") {
                rcpt = line[8..].trim_matches(|c| c == '<' || c == '>').to_string();
                if script.hang_up_on_rcpt == Some(rcpt.as_str()) {
                    return;
                }
                match script.rcpt {
                    Some((who, answer)) if rcpt == who => format!("{answer}\r\n"),
                    _ => "250 2.1.5 ok\r\n".to_string(),
                }
            } else if upper == "RSET" {
                received.resets.fetch_add(1, Ordering::SeqCst);
                "250 2.0.0 reset\r\n".to_string()
            } else if upper == "DATA" {
                reply("354 go ahead\r\n").await;
                let mut data = String::new();
                while let Ok(Some(l)) = lines.next_line().await {
                    if l == "." {
                        break;
                    }
                    data.push_str(&l);
                    data.push('\n');
                }
                let seen = received.data_seen.fetch_add(1, Ordering::SeqCst) + 1;
                if script.drop_on_data == Some(seen) {
                    return;
                }
                received.mails.lock().push((rcpt.clone(), data));
                "250 2.0.0 queued\r\n".to_string()
            } else if upper == "QUIT" {
                reply("221 bye\r\n").await;
                return;
            } else {
                "250 ok\r\n".to_string()
            };
            if !reply(&answer).await {
                return;
            }
        }
    }

    fn sender(port: u16, login: bool) -> SmtpEmailSender {
        let config = SmtpConfig {
            host: " 127.0.0.1 ".into(),
            port,
            security: SmtpSecurity::None,
            username: if login {
                "uptime".into()
            } else {
                String::new()
            },
            password: SecretString::from(if login { "secret" } else { "" }.to_string()),
            ..SmtpConfig::default()
        };
        SmtpEmailSender::new(&config, "status@acme.test", "Uptimepage").unwrap()
    }

    /// A server certificate for 127.0.0.1 signed by a CA no system trusts.
    struct PrivateCa {
        ca_file: tempfile::NamedTempFile,
        acceptor: TlsAcceptor,
    }

    fn private_ca() -> PrivateCa {
        crate::http_client::connector::install_default_crypto_provider();
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::from_params(&ca_params, &ca_key);
        let key = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec!["127.0.0.1".to_string()])
            .unwrap()
            .signed_by(&key, &issuer)
            .unwrap();
        let server = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
            )
            .unwrap();
        let mut ca_file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut ca_file, ca_cert.pem().as_bytes()).unwrap();
        PrivateCa {
            ca_file,
            acceptor: TlsAcceptor::from(Arc::new(server)),
        }
    }

    fn tls_sender(port: u16, ca_file: &str, accept_invalid_certs: bool) -> SmtpEmailSender {
        let config = SmtpConfig {
            host: "127.0.0.1".into(),
            port,
            security: SmtpSecurity::Tls,
            ca_file: ca_file.into(),
            accept_invalid_certs,
            ..SmtpConfig::default()
        };
        SmtpEmailSender::new(&config, "status@acme.test", "Uptimepage").unwrap()
    }

    fn subscriber_mail(to: &str) -> TransactionalEmail {
        TransactionalEmail {
            to: EmailAddress::new(to, ""),
            from: EmailAddress::new("status@acme.test", "Acme Status"),
            template: EmailTemplate::SubscriberConfirm {
                locale: Locale::En,
                page_name: "Acme".into(),
                confirm_url: "https://acme.test/subscribe/confirm?token=x".into(),
                expires_hours: 24,
                unsubscribe_url: "https://acme.test/subscribe/unsubscribe?s=1&t=2".into(),
            },
        }
    }

    async fn send_batch(script: Script, to: &[&str]) -> (BatchResult, Arc<Received>) {
        let (port, received) = stub(script).await;
        let sender = sender(port, script.auth.is_some());
        let mails = to.iter().map(|t| subscriber_mail(t)).collect();
        let batch = sender.prepare_batch(mails, "k1".into()).unwrap();
        (sender.send_prepared(batch).await, received)
    }

    fn delivered(received: &Received) -> Vec<String> {
        received
            .mails
            .lock()
            .iter()
            .map(|(r, _)| r.clone())
            .collect()
    }

    const ABC: [&str; 3] = ["a@example.test", "b@example.test", "c@example.test"];

    #[tokio::test]
    async fn a_mail_goes_out_with_its_headers_and_message_id() {
        let (port, received) = stub(PLAIN).await;
        let id = sender(port, false)
            .send(subscriber_mail("reader@example.test"), SendClass::Immediate)
            .await
            .unwrap();
        let mails = received.mails.lock();
        let (rcpt, data) = &mails[0];
        assert_eq!(rcpt, "reader@example.test");
        assert!(id.0.ends_with("@acme.test"), "{id}");
        assert!(data.contains(&format!("Message-ID: <{id}>")), "{data}");
        let from = data.lines().find(|l| l.starts_with("From:")).unwrap();
        assert!(
            from.contains("Acme Status") && from.contains("<status@acme.test>"),
            "{from}"
        );
        assert!(
            data.contains("List-Unsubscribe: <https://acme.test/subscribe/unsubscribe?s=1&t=2>"),
            "{data}"
        );
        assert!(data.contains("List-Unsubscribe-Post: List-Unsubscribe=One-Click"));
        assert!(data.contains("multipart/alternative"));
    }

    #[tokio::test]
    async fn an_unknown_recipient_is_given_up_and_the_rest_go_out() {
        let script = Script {
            rcpt: Some(("b@example.test", "550 5.1.1 no such user")),
            ..PLAIN
        };
        let (results, received) = send_batch(script, &ABC).await;
        let results = results.unwrap();
        assert!(results[0].is_ok() && results[2].is_ok());
        assert!(matches!(&results[1], Err(EmailError::Rejected(m)) if m.contains("550")));
        assert_eq!(delivered(&received), ["a@example.test", "c@example.test"]);
        assert_eq!(received.resets.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_policy_refusal_of_one_recipient_waits_without_holding_the_rest() {
        let script = Script {
            rcpt: Some(("a@example.test", "550 5.7.1 Recipient address rejected")),
            ..PLAIN
        };
        let (results, received) = send_batch(script, &ABC).await;
        let results = results.unwrap();
        assert!(
            matches!(&results[0], Err(EmailError::Refused(_))),
            "{results:?}"
        );
        assert!(results[1].is_ok() && results[2].is_ok());
        assert_eq!(delivered(&received), ["b@example.test", "c@example.test"]);
    }

    #[tokio::test]
    async fn a_greylisted_recipient_backs_off_on_its_own() {
        let script = Script {
            rcpt: Some(("a@example.test", "450 4.2.0 greylisted, try again later")),
            ..PLAIN
        };
        let (results, received) = send_batch(script, &ABC).await;
        let results = results.unwrap();
        assert!(
            matches!(&results[0], Err(EmailError::Transport(_))),
            "{results:?}"
        );
        assert_eq!(delivered(&received), ["b@example.test", "c@example.test"]);
    }

    #[tokio::test]
    async fn a_refused_sender_holds_the_whole_batch() {
        let script = Script {
            mail_from: Some("553 5.1.8 sender address rejected"),
            ..PLAIN
        };
        let (results, received) = send_batch(script, &ABC).await;
        let failure = results.unwrap_err();
        assert!(
            matches!(failure.error, EmailError::Refused(_)),
            "{:?}",
            failure.error
        );
        assert!(delivered(&received).is_empty());
    }

    #[tokio::test]
    async fn a_connection_lost_after_one_mail_went_out_answers_per_mail() {
        let script = Script {
            drop_on_data: Some(2),
            ..PLAIN
        };
        let (results, received) = send_batch(script, &ABC).await;
        let results = results.expect("one mail went out, so the batch must not be replayed");
        assert!(results[0].is_ok());
        assert!(
            matches!(&results[1], Err(EmailError::Transport(_))),
            "{results:?}"
        );
        assert!(
            matches!(&results[2], Err(EmailError::RateLimited { .. })),
            "never tried, so it uses up no attempt: {results:?}"
        );
        assert_eq!(delivered(&received), ["a@example.test"]);
        assert_eq!(
            received.data_seen.load(Ordering::SeqCst),
            2,
            "the batch stops at the lost connection"
        );
    }

    #[tokio::test]
    async fn a_first_mail_that_may_have_gone_out_is_not_replayed_with_its_batch() {
        let script = Script {
            drop_on_data: Some(1),
            ..PLAIN
        };
        let (results, received) = send_batch(script, &ABC).await;
        let results = results.expect("the server may hold mail 1, so no whole-batch replay");
        assert!(
            matches!(&results[0], Err(EmailError::Transport(_))),
            "{results:?}"
        );
        assert_eq!(received.data_seen.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_recipient_that_breaks_the_session_does_not_hold_its_batch() {
        let script = Script {
            hang_up_on_rcpt: Some("a@example.test"),
            ..PLAIN
        };
        let (results, received) = send_batch(script, &ABC).await;
        let results = results.expect("one recipient's trouble is not the whole batch's");
        assert!(
            matches!(&results[0], Err(EmailError::Transport(_))),
            "{results:?}"
        );
        assert!(
            matches!(&results[1], Err(EmailError::RateLimited { .. })),
            "{results:?}"
        );
        assert!(delivered(&received).is_empty());
    }

    #[tokio::test]
    async fn a_refused_login_fails_the_whole_batch_and_hands_it_back() {
        let (port, received) = stub(Script {
            auth: Some("535 5.7.8 authentication failed"),
            ..PLAIN
        })
        .await;
        let sender = sender(port, true);
        let mails = vec![subscriber_mail("a@example.test")];
        let batch = sender.prepare_batch(mails, "k1".into()).unwrap();
        let body = batch.body().clone();
        let failure = sender.send_prepared(batch).await.unwrap_err();
        assert!(
            matches!(failure.error, EmailError::Refused(_)),
            "{:?}",
            failure.error
        );
        assert_eq!(failure.batch.body(), &body);
        assert!(delivered(&received).is_empty());
    }

    #[tokio::test]
    async fn an_unusable_address_fails_its_own_mail_only() {
        let (results, _) = send_batch(PLAIN, &["not an address", "b@example.test"]).await;
        let results = results.unwrap();
        assert!(matches!(&results[0], Err(EmailError::Rejected(m)) if m.contains("recipient")));
        assert!(results[1].is_ok());
    }

    #[tokio::test]
    async fn a_batch_stored_by_another_provider_is_refused_not_sent() {
        let (port, received) = stub(PLAIN).await;
        let foreign =
            PreparedBatch::from_parts("k1".into(), br#"[{"from":"x"}]"#.to_vec().into(), 1);
        let failure = sender(port, false)
            .send_prepared(foreign)
            .await
            .unwrap_err();
        assert!(matches!(failure.error, EmailError::Rejected(_)));
        assert!(delivered(&received).is_empty());
    }

    #[tokio::test]
    async fn a_private_ca_is_trusted_only_through_ca_file() {
        let ca = private_ca();
        let (port, received) = serve(PLAIN, Some(ca.acceptor.clone())).await;
        let mail = || subscriber_mail("reader@example.test");

        let err = tls_sender(port, "", false)
            .send(mail(), SendClass::Immediate)
            .await
            .unwrap_err();
        assert!(
            matches!(err, EmailError::Refused(_)),
            "an untrusted certificate is our setup to fix: {err:?}"
        );

        let ca_file = ca.ca_file.path().to_str().unwrap();
        tls_sender(port, ca_file, false)
            .send(mail(), SendClass::Immediate)
            .await
            .unwrap();
        assert_eq!(delivered(&received), ["reader@example.test"]);
    }

    #[tokio::test]
    async fn skipping_certificate_checks_takes_any_certificate() {
        let ca = private_ca();
        let (port, received) = serve(PLAIN, Some(ca.acceptor.clone())).await;
        tls_sender(port, "", true)
            .send(subscriber_mail("reader@example.test"), SendClass::Immediate)
            .await
            .unwrap();
        assert_eq!(delivered(&received), ["reader@example.test"]);
    }

    #[test]
    fn a_ca_file_without_a_certificate_stops_the_boot() {
        let build = |ca_file: &str| {
            let config = SmtpConfig {
                host: "mail.example.test".into(),
                ca_file: ca_file.into(),
                ..SmtpConfig::default()
            };
            SmtpEmailSender::new(&config, "status@acme.test", "Uptimepage").err()
        };
        let missing = build("/nonexistent/ca.pem").expect("missing file");
        assert!(
            format!("{missing:#}").contains("email.smtp.ca_file"),
            "{missing:#}"
        );

        let mut empty = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut empty, b"not a certificate").unwrap();
        let empty = build(empty.path().to_str().unwrap()).expect("no certificate");
        assert!(
            format!("{empty:#}").contains("holds no PEM certificate"),
            "{empty:#}"
        );
    }

    #[test]
    fn each_answer_maps_to_the_kind_a_retry_reads() {
        use Scope::{Mail, Server, Session};
        use Stage::{Message, Recipient, Sender};
        let kind = |f: Failure| (f.error.as_label(), f.scope);
        let at =
            |stage, code, detail: &str| kind(classify(stage, Some(code), false, detail.into()));

        assert_eq!(
            at(Stage::Session, 535, "535 5.7.8 auth failed"),
            ("refused", Server)
        );
        assert_eq!(
            at(Stage::Session, 454, "454 4.7.0 TLS not available"),
            ("rate_limited", Server)
        );
        assert_eq!(
            at(Sender, 553, "553 5.1.8 sender rejected"),
            ("refused", Server)
        );
        assert_eq!(
            at(Sender, 550, "550 5.4.5 daily sending quota exceeded"),
            ("refused", Server)
        );
        assert_eq!(
            at(Sender, 451, "451 4.3.0 local error"),
            ("rate_limited", Server)
        );
        assert_eq!(
            at(Recipient, 421, "421 4.4.2 closing"),
            ("rate_limited", Server)
        );
        assert_eq!(
            at(Recipient, 452, "452 4.3.1 insufficient system resources"),
            ("rate_limited", Server)
        );
        assert_eq!(
            at(Recipient, 553, "553 5.1.8 Sender address rejected"),
            ("refused", Server)
        );
        assert_eq!(
            at(Recipient, 550, "550 5.1.1 no such user"),
            ("rejected", Mail)
        );
        assert_eq!(
            at(Recipient, 550, "550 5.2.1 mailbox disabled"),
            ("rejected", Mail)
        );
        assert_eq!(
            at(Message, 554, "554 5.2.0 SubmissionQuotaExceededException"),
            ("refused", Mail)
        );
        assert_eq!(
            at(Recipient, 554, "554 5.7.1 Relay access denied"),
            ("refused", Mail)
        );
        assert_eq!(
            at(Recipient, 550, "550 relay not permitted"),
            ("refused", Mail)
        );
        assert_eq!(
            at(Recipient, 452, "452 4.2.2 mailbox full"),
            ("transport", Mail)
        );
        assert_eq!(
            at(Recipient, 451, "451 4.7.1 try again later"),
            ("transport", Mail)
        );
        assert_eq!(
            at(Message, 550, "550 5.7.60 cannot send as this sender"),
            ("refused", Mail)
        );
        assert_eq!(
            at(Message, 552, "552 5.3.4 message too big"),
            ("rejected", Mail)
        );
        assert_eq!(
            kind(classify(
                Stage::Session,
                None,
                true,
                "bad certificate".into()
            )),
            ("refused", Server)
        );
        assert_eq!(
            kind(classify(Recipient, None, false, "connection reset".into())),
            ("transport", Session)
        );
    }

    #[test]
    fn only_a_whole_enhanced_code_counts() {
        assert_eq!(enhanced_code("550 5.7.1 denied"), Some((7, 1)));
        assert_eq!(enhanced_code("450 4.1.8 <a@b.c>"), Some((1, 8)));
        assert_eq!(enhanced_code("250 2.0.0 ok"), None);
        assert_eq!(enhanced_code("550 5.7 denied"), None);
        assert_eq!(enhanced_code("550 5.7.1.2 denied"), None);
        assert_eq!(enhanced_code("550 <a.b@c.d> unknown"), None);
        assert_eq!(
            enhanced_code("550 sorry, no mailbox here by that name. (#5.1.1)"),
            Some((1, 1))
        );
        assert_eq!(enhanced_code("550 5.1.1: no such user"), Some((1, 1)));
    }

    #[test]
    fn a_mail_never_tried_waits_without_using_an_attempt() {
        let halt = |scope, error| untried(&Failure::new(scope, error)).as_label();
        assert_eq!(
            halt(Scope::Session, EmailError::Transport("reset".into())),
            "rate_limited"
        );
        assert_eq!(
            halt(Scope::Session, EmailError::Rejected("550".into())),
            "rate_limited"
        );
        assert_eq!(
            halt(Scope::Session, EmailError::Refused("554 5.7.1".into())),
            "rate_limited",
            "one recipient's refusal says nothing about the mails after it"
        );
        assert_eq!(
            halt(Scope::Server, EmailError::Refused("535".into())),
            "refused"
        );
    }

    #[test]
    fn only_a_public_host_name_is_kept_for_hello() {
        assert!(is_public_name("mx1.acme.test"));
        for name in [
            "3f2a1b9c0d4e",
            "localhost.localdomain",
            "uptime.localdomain",
            "box.lan",
            "nas.local",
            "app.internal",
            "10.0.0.5",
        ] {
            assert!(!is_public_name(name), "{name}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_mail_with_no_free_session_is_deferred_without_sending() {
        let sender = sender(1, false);
        let _held = sender
            .sessions
            .acquire_many(MAX_SESSIONS as u32)
            .await
            .unwrap();
        let err = sender
            .send(subscriber_mail("reader@example.test"), SendClass::Immediate)
            .await
            .unwrap_err();
        assert!(matches!(err, EmailError::Deferred { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn bulk_mail_leaves_a_session_for_alerts() {
        let (port, received) = stub(PLAIN).await;
        let sender = sender(port, false);
        let _sweeps = sender
            .bulk_sessions
            .acquire_many(MAX_BULK_SESSIONS as u32)
            .await
            .unwrap();
        let _their_sessions = sender
            .sessions
            .acquire_many(MAX_BULK_SESSIONS as u32)
            .await
            .unwrap();
        sender
            .send(subscriber_mail("reader@example.test"), SendClass::Immediate)
            .await
            .unwrap();
        assert_eq!(delivered(&received), ["reader@example.test"]);
    }

    #[test]
    fn a_bare_host_name_says_hello_as_the_sender_domain() {
        match hello_name("status@acme.test") {
            ClientId::Domain(name) => assert!(name.contains('.'), "{name}"),
            other => panic!("{other:?}"),
        }
    }
}
