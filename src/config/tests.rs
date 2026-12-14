use super::runtime::{PROJECT_BOT_URL, user_agent_linking};
use super::*;
use config::FileFormat;
use secrecy::ExposeSecret;

/// Self-hosters get the roomiest plan without configuring anything, so the
/// default is the whole feature; a revert to `free` would be silent.
#[test]
fn boot_seeding_defaults_to_the_largest_plan() {
    // The `Default` impl, not the merged config: a stray
    // UPTIMEPAGE_QUOTAS__DEFAULT_PLAN in the shell would answer for it.
    assert_eq!(QuotasConfig::default().default_plan, "team");
}

/// An override naming one quota key must not blank the others.
#[test]
fn a_partial_quotas_table_keeps_the_other_defaults() {
    let partial: QuotasConfig = Config::builder()
        .add_source(File::from_str("default_plan = 'free'", FileFormat::Toml))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    assert_eq!(partial.default_plan, "free");
    assert_eq!(partial.plan_cache_ttl_secs, 300);
}

/// The bot page spells the version out by hand, so a stale sample teaches
/// site owners to allowlist a string our probes no longer send.
#[test]
fn the_bot_page_quotes_the_user_agent_that_links_it() {
    let sent = user_agent_linking(PROJECT_BOT_URL);
    assert!(
        include_str!("../../docs/bot.md").contains(&sent),
        "docs/bot.md does not quote {sent:?}"
    );
}

#[test]
fn an_override_replaces_the_whole_user_agent() {
    let mut cfg = AppConfig::load().expect("load").http_client;
    cfg.bot_url = String::new();
    assert!(
        cfg.effective_user_agent()
            .ends_with(&format!("; +{PROJECT_BOT_URL})"))
    );
    cfg.bot_url = "https://status.example.test/bot".into();
    assert!(
        cfg.effective_user_agent()
            .ends_with("; +https://status.example.test/bot)")
    );
    cfg.user_agent = "acme-probe/2".into();
    assert_eq!(cfg.effective_user_agent(), "acme-probe/2");
}

fn scheduler_from(toml: &str) -> SchedulerConfig {
    Config::builder()
        .add_source(File::from_str(toml, FileFormat::Toml))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap()
}

#[test]
fn scheduler_enabled_defaults_true_and_parses_false() {
    assert!(scheduler_from("target_refresh_interval_secs = 30").enabled);
    assert!(!scheduler_from("enabled = false\ntarget_refresh_interval_secs = 30").enabled);
}

#[test]
fn help_form_stays_off_until_an_address_is_configured() {
    let mut cfg = TransactionalEmailConfig::default();
    assert!(!cfg.support_enabled(), "default ships with no address");
    cfg.support_address = "   ".into();
    assert!(!cfg.support_enabled(), "whitespace is not an address");
    cfg.support_address = "hello@example.test".into();
    assert!(cfg.support_enabled());
}

#[test]
fn every_purge_window_the_nightly_job_binds_rejects_zero() {
    for set_zero in [
        (|c: &mut AppConfig| c.retention.login_attempts_days = 0) as fn(&mut AppConfig),
        |c: &mut AppConfig| c.retention.quota_events_days = 0,
        |c: &mut AppConfig| c.retention.audit_log_days = 0,
        |c: &mut AppConfig| c.retention.mcp_audit_days = 0,
        |c: &mut AppConfig| c.retention.page_access_events_days = 0,
        |c: &mut AppConfig| c.auth.session.idle_timeout_days = 0,
        |c: &mut AppConfig| c.tenancy.deletion_grace_period_days = 0,
    ] {
        let mut cfg = AppConfig::load().expect("load");
        assert!(
            cfg.validate_quotas_and_limits().is_ok(),
            "defaults are sane"
        );
        set_zero(&mut cfg);
        assert!(
            cfg.validate_quotas_and_limits().is_err(),
            "a zero purge window must not boot"
        );
    }
}

#[test]
fn closing_window_must_outlast_a_tick_or_every_lost_notice_expires() {
    let mut cfg = AppConfig::load().expect("load");
    cfg.escalation.tick_interval_secs = 15;
    cfg.escalation.closing_window_secs = 15;
    assert!(cfg.validate_quotas_and_limits().is_err());
    cfg.escalation.closing_window_secs = 16;
    assert!(cfg.validate_quotas_and_limits().is_ok());
}

fn agent_cfg(url: &str) -> AppConfig {
    let mut cfg = AppConfig::load().expect("load");
    cfg.agent.enabled = true;
    cfg.agent.control_plane_url = url.to_string();
    cfg.agent.region = "eu-helsinki".into();
    cfg.agent.token = SecretString::from("agent-token".to_string());
    cfg
}

#[test]
fn agent_https_control_plane_passes() {
    agent_cfg("https://app.example.com")
        .validate_runtime()
        .expect("https passes");
}

#[test]
fn agent_cleartext_control_plane_rejected() {
    let err = agent_cfg("http://app.example.com")
        .validate_runtime()
        .expect_err("cleartext rejected");
    assert!(err.to_string().contains("https"), "{err}");
}

#[test]
fn agent_cleartext_allowed_with_private_targets_optin() {
    let mut cfg = agent_cfg("http://127.0.0.1:8080");
    cfg.security.allow_private_targets = true;
    cfg.validate_runtime()
        .expect("cleartext ok when private opted in");
}

fn storage_cfg() -> AppConfig {
    let mut cfg = AppConfig::load().expect("load");
    cfg.storage.allow_default_credentials = false;
    cfg.storage.postgres.url = "postgres://monitor:monitor@localhost:5432/monitor".into();
    cfg.storage.clickhouse.password = SecretString::from("monitor".to_string());
    cfg
}

#[test]
fn shipped_postgres_credentials_rejected() {
    let err = storage_cfg()
        .validate_storage()
        .expect_err("shipped pg credentials rejected");
    assert!(err.to_string().contains("storage.postgres.url"), "{err}");
}

#[test]
fn shipped_clickhouse_password_rejected() {
    let mut cfg = storage_cfg();
    cfg.storage.postgres.url = "postgres://monitor:s3cret@localhost:5432/monitor".into();
    let err = cfg
        .validate_storage()
        .expect_err("shipped ch password rejected");
    assert!(
        err.to_string().contains("storage.clickhouse.password"),
        "{err}"
    );
}

#[test]
fn empty_clickhouse_password_rejected() {
    let mut cfg = storage_cfg();
    cfg.storage.postgres.url = "postgres://monitor:s3cret@localhost:5432/monitor".into();
    cfg.storage.clickhouse.password = SecretString::from(String::new());
    cfg.validate_storage()
        .expect_err("empty ch password rejected");
}

#[test]
fn overridden_credentials_pass() {
    let mut cfg = storage_cfg();
    cfg.storage.postgres.url = "postgres://monitor:s3cret@localhost:5432/monitor".into();
    cfg.storage.clickhouse.password = SecretString::from("s3cret".to_string());
    cfg.validate_storage().expect("overridden credentials pass");
}

#[test]
fn opt_in_allows_shipped_credentials() {
    let mut cfg = storage_cfg();
    cfg.storage.allow_default_credentials = true;
    cfg.validate_storage().expect("opt-in bypasses the guard");
}

#[test]
fn an_insert_hold_outside_its_range_is_rejected() {
    let mut cfg = AppConfig::load().expect("load");
    cfg.validate_clickhouse_coalescing()
        .expect("shipped hold passes");
    for (ms, ok) in [(199, false), (200, true), (3_000, true), (3_001, false)] {
        cfg.storage.clickhouse.coalesce_window_ms = ms;
        let res = cfg.validate_clickhouse_coalescing();
        assert_eq!(res.is_ok(), ok, "{ms}ms: {res:?}");
    }
    cfg.storage.clickhouse.async_insert = false;
    cfg.validate_clickhouse_coalescing()
        .expect("unused hold is not checked");
}

#[test]
fn bootstrap_disabled_by_default_and_org_name_survives_a_partial_table() {
    let loaded = AppConfig::load().expect("load");
    assert!(loaded.bootstrap.email.is_empty());
    assert_eq!(loaded.bootstrap.org_name, "My Org");

    // An override file naming only `email` must not blank the org name.
    let partial: BootstrapConfig = Config::builder()
        .add_source(File::from_str("email = 'a@b.test'", FileFormat::Toml))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    assert_eq!(partial.org_name, "My Org");
}

/// `[auth.microsoft]` flattens the shared client fields onto the section, so
/// TOML and env must both land on them rather than on a nested `client` table.
#[test]
fn microsoft_section_reads_the_flattened_client_fields() {
    let cfg: MicrosoftOauthConfig = Config::builder()
        .add_source(File::from_str(
            r#"
client_id = "cid"
client_secret = "sec"
redirect_url = "https://app.example.test/auth/microsoft/callback"
tenant = "organizations"
"#,
            FileFormat::Toml,
        ))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    assert!(cfg.client.is_configured());
    assert_eq!(cfg.tenant, "organizations");
}

/// The default config under exactly these env vars, through the loader's own
/// env source.
fn try_with_env(vars: &[(&str, &str)]) -> std::result::Result<AppConfig, config::ConfigError> {
    let env = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Config::builder()
        .add_source(File::with_name(DEFAULT_CONFIG_PATH))
        .add_source(env_source().source(Some(env)))
        .build()?
        .try_deserialize()
}

fn with_env(vars: &[(&str, &str)]) -> AppConfig {
    try_with_env(vars).unwrap()
}

#[test]
fn microsoft_env_keys_reach_the_flattened_client() {
    let cfg = with_env(&[
        ("UPTIMEPAGE_AUTH__MICROSOFT__CLIENT_ID", "cid"),
        ("UPTIMEPAGE_AUTH__MICROSOFT__CLIENT_SECRET", "sec"),
        (
            "UPTIMEPAGE_AUTH__MICROSOFT__REDIRECT_URL",
            "https://app.example.test/auth/microsoft/callback",
        ),
        ("UPTIMEPAGE_AUTH__MICROSOFT__TENANT", "organizations"),
    ]);
    assert!(cfg.auth.microsoft.client.is_configured());
    assert_eq!(cfg.auth.microsoft.tenant, "organizations");
    assert!(cfg.auth.microsoft_login_enabled());
}

/// `[auth.gitlab]` flattens the shared client fields onto the section, so TOML
/// and env must both land on them rather than on a nested `client` table.
#[test]
fn gitlab_section_reads_the_flattened_client_fields() {
    let cfg: GitlabOauthConfig = Config::builder()
        .add_source(File::from_str(
            r#"
client_id = "cid"
client_secret = "sec"
redirect_url = "https://app.example.test/auth/gitlab/callback"
base_url = "https://git.corp.test"
"#,
            FileFormat::Toml,
        ))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    assert!(cfg.client.is_configured());
    assert_eq!(cfg.base_url, "https://git.corp.test");
}

#[test]
fn gitlab_env_keys_reach_the_flattened_client() {
    let cfg = with_env(&[
        ("UPTIMEPAGE_AUTH__GITLAB__CLIENT_ID", "cid"),
        ("UPTIMEPAGE_AUTH__GITLAB__CLIENT_SECRET", "sec"),
        (
            "UPTIMEPAGE_AUTH__GITLAB__REDIRECT_URL",
            "https://app.example.test/auth/gitlab/callback",
        ),
        ("UPTIMEPAGE_AUTH__GITLAB__BASE_URL", "https://git.corp.test"),
    ]);
    assert!(cfg.auth.gitlab.client.is_configured());
    assert_eq!(cfg.auth.gitlab.base_url, "https://git.corp.test");
    assert!(cfg.auth.gitlab_login_enabled());
}

/// Slack client ids look like decimals; read as an f64 this one came back as
/// `2923044121.1187067` and Slack refused it.
#[test]
fn numeric_looking_env_strings_arrive_verbatim() {
    let cfg = with_env(&[
        (
            "UPTIMEPAGE_SLACK_OAUTH__CLIENT_ID",
            "2923044121.11870682879441",
        ),
        ("UPTIMEPAGE_SLACK_OAUTH__CLIENT_SECRET", "0071"),
        (
            "UPTIMEPAGE_DISCORD_OAUTH__CLIENT_ID",
            "18446744073709551616123",
        ),
    ]);
    assert_eq!(cfg.slack_oauth.client_id, "2923044121.11870682879441");
    assert_eq!(cfg.slack_oauth.client_secret.expose_secret(), "0071");
    assert_eq!(cfg.discord_oauth.client_id, "18446744073709551616123");
}

#[test]
fn env_strings_still_fill_bool_and_number_fields() {
    let cfg = with_env(&[
        ("UPTIMEPAGE_SECURITY__ALLOW_PRIVATE_TARGETS", "true"),
        ("UPTIMEPAGE_DNS__CACHE_SIZE", "42"),
    ]);
    assert!(cfg.security.allow_private_targets);
    assert_eq!(cfg.dns.cache_size, 42);
}

#[test]
fn list_fields_read_a_comma_separated_env_string() {
    let cfg = with_env(&[
        (
            "UPTIMEPAGE_SECURITY__TRUSTED_PROXIES",
            "172.16.0.0/12,127.0.0.0/8, ::1/128",
        ),
        ("UPTIMEPAGE_DNS__SERVERS", "9.9.9.9:53"),
    ]);
    let proxies: Vec<String> = cfg
        .security
        .trusted_proxies
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(proxies, ["172.16.0.0/12", "127.0.0.0/8", "::1/128"]);
    assert_eq!(cfg.dns.servers, ["9.9.9.9:53"]);
}

#[test]
fn list_fields_read_a_toml_array_the_same_way() {
    let cfg: SecurityConfig = Config::builder()
        .add_source(File::from_str(
            r#"
allow_private_targets = false
trusted_proxies = ["10.0.0.0/8", " ::1/128 ", ""]
"#,
            FileFormat::Toml,
        ))
        .build()
        .unwrap()
        .try_deserialize()
        .unwrap();
    let proxies: Vec<String> = cfg
        .trusted_proxies
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(proxies, ["10.0.0.0/8", "::1/128"]);
}

#[test]
fn api_token_prefix_length_outside_its_bounds_fails_the_boot() {
    const KEY: &str = "UPTIMEPAGE_AUTH__API_TOKENS__PREFIX_VISIBLE_CHARS";
    assert!(with_env(&[]).validate_api_tokens().is_ok());
    for ok in ["16", "29"] {
        assert!(with_env(&[(KEY, ok)]).validate_api_tokens().is_ok(), "{ok}");
    }
    for bad in ["15", "30", "51"] {
        assert!(
            with_env(&[(KEY, bad)]).validate_api_tokens().is_err(),
            "{bad}"
        );
    }
}

#[test]
fn a_blank_dns_servers_env_string_fails_the_boot() {
    assert!(with_env(&[]).validate_dns().is_ok());
    let blank = with_env(&[("UPTIMEPAGE_DNS__SERVERS", " , ")]);
    assert!(blank.dns.servers.is_empty());
    assert!(blank.validate_dns().is_err());
}

#[test]
fn an_empty_list_env_string_is_an_empty_list() {
    let cfg = with_env(&[("UPTIMEPAGE_SECURITY__TRUSTED_PROXIES", "")]);
    assert!(cfg.security.trusted_proxies.is_empty());
}

/// A mistyped range stops the boot instead of quietly narrowing who is trusted.
#[test]
fn a_bad_list_entry_fails_the_load_and_names_it() {
    let err = try_with_env(&[(
        "UPTIMEPAGE_SECURITY__TRUSTED_PROXIES",
        "10.0.0.0/8,10.0.0.0/33",
    )])
    .unwrap_err();
    assert!(err.to_string().contains("10.0.0.0/33"), "{err}");
}

/// Any key the shipped config sets can be set from the environment instead,
/// and the string it arrives as lands the same value in bool and number fields.
#[test]
fn every_shipped_scalar_reads_the_same_from_an_env_string() {
    fn leaves(table: &toml::Table, path: &mut Vec<String>, out: &mut Vec<(String, String)>) {
        for (key, value) in table {
            path.push(key.to_uppercase());
            let raw = match value {
                toml::Value::Table(inner) => {
                    leaves(inner, path, out);
                    None
                }
                toml::Value::String(s) => Some(s.clone()),
                toml::Value::Integer(i) => Some(i.to_string()),
                toml::Value::Float(f) => Some(f.to_string()),
                toml::Value::Boolean(b) => Some(b.to_string()),
                toml::Value::Array(_) | toml::Value::Datetime(_) => None,
            };
            if let Some(raw) = raw {
                out.push((format!("{ENV_PREFIX}_{}", path.join(ENV_SEPARATOR)), raw));
            }
            path.pop();
        }
    }

    let shipped: toml::Table = std::fs::read_to_string(DEFAULT_CONFIG_PATH)
        .unwrap()
        .parse()
        .unwrap();
    let mut vars = Vec::new();
    leaves(&shipped, &mut Vec::new(), &mut vars);
    assert!(
        vars.iter().any(|(k, _)| k == "UPTIMEPAGE_DNS__CACHE_SIZE"),
        "the walk missed the shipped keys"
    );
    let vars: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();

    let as_json = |cfg: AppConfig| serde_json::to_value(cfg).unwrap();
    assert_eq!(as_json(with_env(&vars)), as_json(with_env(&[])));
}

/// An unaddressable instance stops the boot rather than signing users in
/// against the wrong GitLab.
#[test]
fn an_unaddressable_gitlab_instance_fails_the_boot() {
    let mut cfg = with_env(&[]);
    cfg.auth.gitlab.client.client_id = "cid".into();
    cfg.auth.gitlab.client.client_secret = "sec".to_string().into();
    cfg.auth.gitlab.client.redirect_url = "https://app.example.test/cb".into();

    cfg.auth.gitlab.base_url = "https://git.corp.test".into();
    assert!(cfg.validate_gitlab_oauth().is_ok());

    cfg.auth.gitlab.base_url = "http://git.corp.test".into();
    assert!(cfg.validate_gitlab_oauth().is_err());

    cfg.auth.gitlab.client.client_id = String::new();
    assert!(cfg.validate_gitlab_oauth().is_ok());
}

/// A mistyped single-tenant lock stops the boot rather than widening.
#[test]
fn an_unaddressable_microsoft_tenant_fails_the_boot() {
    let mut cfg = with_env(&[]);
    cfg.auth.microsoft.client.client_id = "cid".into();
    cfg.auth.microsoft.client.client_secret = "sec".to_string().into();
    cfg.auth.microsoft.client.redirect_url = "https://app.example.test/cb".into();

    cfg.auth.microsoft.tenant = "contoso.com".into();
    assert!(cfg.validate_microsoft_oauth().is_ok());

    cfg.auth.microsoft.tenant = "contoso.com/".into();
    assert!(cfg.validate_microsoft_oauth().is_err());

    cfg.auth.microsoft.client.client_id = String::new();
    assert!(cfg.validate_microsoft_oauth().is_ok());
}

/// The field defaults to `true`, so a misplaced or misspelled key loads as if
/// it were there. Only reading the parsed tree by path catches that.
#[test]
fn the_shipped_config_puts_open_signup_where_auth_reads_it() {
    let shipped = include_str!("../../config/default.toml");
    let built = Config::builder()
        .add_source(File::from_str(shipped, FileFormat::Toml))
        .build()
        .expect("shipped config builds");
    assert_eq!(
        built.get_bool("auth.open_signup").ok(),
        Some(true),
        "auth.open_signup is missing from the shipped config, or sits under another table"
    );

    let cfg: crate::config::AppConfig = built
        .try_deserialize()
        .expect("shipped config deserialises");
    assert!(cfg.auth.open_signup, "and it reaches the field");
}

fn ms(tenant: &str) -> MicrosoftOauthConfig {
    MicrosoftOauthConfig {
        tenant: tenant.into(),
        ..MicrosoftOauthConfig::default()
    }
}

fn gl(base_url: &str) -> GitlabOauthConfig {
    GitlabOauthConfig {
        base_url: base_url.into(),
        ..GitlabOauthConfig::default()
    }
}

#[test]
fn only_addressable_tenants_pass_validation() {
    for ok in [
        "common",
        "organizations",
        "consumers",
        "72f988bf-86f1-41af-91ab-2d7cd011db47",
        "contoso.com",
    ] {
        assert!(ms(ok).tenant_is_valid(), "{ok} should be accepted");
    }
    // Each of these would otherwise widen a single-tenant lock to `common`.
    for bad in [
        "",
        "..",
        ".",
        "../../evil",
        "contoso.com/",
        "{72f988bf}",
        "a b",
    ] {
        assert!(!ms(bad).tenant_is_valid(), "{bad:?} should be rejected");
    }
}

#[test]
fn only_an_https_origin_passes_validation() {
    for ok in [
        "https://gitlab.com",
        "https://gitlab.com/",
        "https://git.corp.test:8443",
        "https://git.corp.test/gitlab",
    ] {
        assert!(gl(ok).base_url_is_valid(), "{ok} should be accepted");
    }
    for bad in [
        "",
        "gitlab.com",
        "http://gitlab.com",
        "https://",
        "https://user:pw@gitlab.com",
        "https://gitlab.com?a=1",
        "https://gitlab.com#f",
    ] {
        assert!(!gl(bad).base_url_is_valid(), "{bad:?} should be rejected");
    }
}

#[test]
fn resend_boot_needs_the_api_key_and_a_well_formed_from_address() {
    let mut cfg = AppConfig::load().expect("load");
    cfg.email.provider = EmailProvider::Log;
    cfg.email.from_address = String::new();
    cfg.email.support_address = String::new();
    cfg.email.resend.api_key = secrecy::SecretString::from(String::new());
    assert!(
        cfg.validate_email().is_ok(),
        "the log provider needs nothing"
    );

    cfg.email.provider = EmailProvider::Memory;
    let err = cfg
        .validate_email()
        .expect_err("test-only provider")
        .to_string();
    assert!(err.contains("for tests"), "{err}");

    cfg.email.provider = EmailProvider::Resend;
    let err = cfg.validate_email().expect_err("no key").to_string();
    assert!(err.contains("email.resend.api_key"), "{err}");

    cfg.email.resend.api_key = secrecy::SecretString::from("re_test_key".to_string());
    let err = cfg.validate_email().expect_err("no sender").to_string();
    assert!(err.contains("email.from_address is required"), "{err}");

    cfg.email.from_address = "hello@example.test".into();
    assert!(cfg.validate_email().is_ok());
}

#[test]
fn smtp_boot_needs_a_host_a_sender_and_a_whole_login() {
    let mut cfg = AppConfig::load().expect("load");
    cfg.email.provider = EmailProvider::Smtp;
    cfg.email.from_address = "hello@example.test".into();
    cfg.email.support_address = String::new();
    cfg.email.smtp = SmtpConfig::default();
    let err = cfg.validate_email().expect_err("no host").to_string();
    assert!(err.contains("email.smtp.host"), "{err}");

    cfg.email.smtp.host = "mail.example.test".into();
    assert!(
        cfg.validate_email().is_ok(),
        "a relay that takes mail without a login"
    );

    cfg.email.smtp.username = "uptime".into();
    let err = cfg.validate_email().expect_err("no password").to_string();
    assert!(err.contains("set together"), "{err}");

    cfg.email.smtp.password = secrecy::SecretString::from("secret".to_string());
    assert!(cfg.validate_email().is_ok());

    cfg.email.smtp.username = String::new();
    let err = cfg.validate_email().expect_err("no username").to_string();
    assert!(err.contains("set together"), "{err}");

    cfg.email.smtp.username = "uptime".into();
    cfg.email.smtp.security = SmtpSecurity::None;
    assert!(
        cfg.validate_email().is_ok(),
        "a home lab relay without TLS is allowed"
    );

    cfg.email.from_address = String::new();
    let err = cfg.validate_email().expect_err("no sender").to_string();
    assert!(err.contains("email.from_address is required"), "{err}");
}

#[test]
fn smtp_port_follows_security_unless_set() {
    let mut smtp = SmtpConfig::default();
    assert_eq!(smtp.port(), 587);
    smtp.security = SmtpSecurity::Tls;
    assert_eq!(smtp.port(), 465);
    smtp.security = SmtpSecurity::None;
    assert_eq!(smtp.port(), 25);
    smtp.port = 2525;
    assert_eq!(smtp.port(), 2525);
}

#[test]
fn a_configured_mailbox_must_be_bare_under_every_provider() {
    let mut cfg = AppConfig::load().expect("load");
    cfg.email.provider = EmailProvider::Log;
    for bad in [
        "hello",
        "Acme <hello@example.test>",
        " hello@example.test",
        "hello@example.test\n",
        "hello@acme@example.test",
        "alerts@localhost",
    ] {
        cfg.email.from_address = bad.into();
        let err = cfg.validate_email().expect_err(bad).to_string();
        assert!(err.contains("email.from_address must be"), "{bad:?}: {err}");
    }
    cfg.email.from_address = "hello@example.test".into();

    cfg.email.support_address = "Ops <ops@example.test>".into();
    let err = cfg.validate_email().expect_err("support").to_string();
    assert!(err.contains("email.support_address must be"), "{err}");
    cfg.email.support_address = "ops@example.test".into();
    assert!(cfg.validate_email().is_ok());
}
#[test]
fn an_ask_bind_without_the_subdomain_surface_is_refused_at_boot() {
    // The listener would otherwise come up and refuse every certificate for
    // good, failing each customer's handshake silently.
    let mut cfg = AppConfig::load().expect("config");
    cfg.server.custom_domain_ask_bind = "127.0.0.1:9443".into();
    cfg.tenancy.subdomain_public_routes = false;
    assert!(cfg.validate_custom_domain_ask().is_err());

    cfg.tenancy.subdomain_public_routes = true;
    assert!(cfg.validate_custom_domain_ask().is_ok());

    cfg.tenancy.subdomain_public_routes = false;
    cfg.server.custom_domain_ask_bind = String::new();
    assert!(cfg.validate_custom_domain_ask().is_ok());
}

#[test]
fn a_discord_public_key_must_be_one() {
    let read = |key: &str| {
        serde_json::from_value::<super::DiscordInteractionsConfig>(
            serde_json::json!({ "public_key": key }),
        )
    };
    assert!(!read("").unwrap().enabled());
    assert!(!read("  ").unwrap().enabled());
    let key = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";
    let cfg = read(key).unwrap();
    assert!(cfg.enabled());
    assert_eq!(serde_json::to_value(&cfg).unwrap()["public_key"], key);
    assert!(read(&key.to_uppercase()).unwrap().enabled());
    assert!(read("not a key").is_err());
    assert!(read(&key[2..]).is_err());
}

#[test]
fn the_site_origin_is_a_bare_origin() {
    let mut cfg = AppConfig::load().expect("load");
    cfg.auth.session.cookie_domain = String::new();
    for (origin, ok) in [
        ("", true),
        ("https://example.test", true),
        ("http://lvh.me:8080", true),
        ("https://example.test/", false),
        ("https://example.test/docs", false),
        ("https://Example.test", false),
        ("https://example.test:443", false),
        ("https://user@example.test", false),
        ("ftp://example.test", false),
        ("https://", false),
    ] {
        cfg.site.origin = origin.into();
        assert_eq!(cfg.validate_site().is_ok(), ok, "{origin:?}");
    }
}

/// A session cookie scoped to the site's zone would ride along to every site
/// request.
#[test]
fn a_session_cookie_covering_the_site_does_not_boot() {
    let mut cfg = AppConfig::load().expect("load");
    cfg.site.origin = "https://example.test:8443".into();
    for (cookie_domain, ok) in [
        (".example.test", false),
        ("example.test", false),
        ("app.example.test", true),
        (".other-zone.net", true),
        ("", true),
    ] {
        cfg.auth.session.cookie_domain = cookie_domain.into();
        assert_eq!(cfg.validate_site().is_ok(), ok, "{cookie_domain:?}");
    }
}

/// The app answers 404 on the site's host and its `www` alias, so a site named
/// after the app's own host would lock out everything but the health probes.
#[test]
fn a_site_on_the_apps_own_host_does_not_boot() {
    let mut cfg = AppConfig::load().expect("load");
    cfg.auth.session.cookie_domain = String::new();
    cfg.public_status.base_domain = "example.org".into();
    cfg.auth.public_base_url = "https://status.example.test".into();
    for (origin, ok) in [
        ("https://status.example.test", false),
        ("https://app.example.org", false),
        ("https://example.test", true),
        ("https://example.org", true),
        ("https://www.status.example.test", true),
    ] {
        cfg.site.origin = origin.into();
        assert_eq!(cfg.validate_site().is_ok(), ok, "{origin:?}");
    }
    cfg.auth.public_base_url = "https://www.example.test".into();
    cfg.site.origin = "https://example.test".into();
    assert!(
        cfg.validate_site().is_err(),
        "the www alias is the site's too"
    );

    // Another port on the same host is another origin, so neither covers the
    // other.
    cfg.auth.public_base_url = "http://localhost:8080".into();
    cfg.site.origin = "http://localhost:3000".into();
    assert!(cfg.validate_site().is_ok());
    cfg.site.origin = "http://localhost:8080".into();
    assert!(cfg.validate_site().is_err());

    // Without the app's own origin there is nothing to tell the site from.
    cfg.auth.public_base_url = String::new();
    cfg.site.origin = "https://example.test".into();
    assert!(cfg.validate_site().is_err());
}

#[test]
fn the_site_covers_its_host_and_www_on_its_own_port() {
    let site = |origin: &str| crate::config::SiteConfig {
        origin: origin.into(),
    };
    let apex = site("https://example.test");
    for (host, covered) in [
        ("example.test", true),
        ("EXAMPLE.test", true),
        ("example.test.", true),
        ("example.test:443", true),
        ("www.example.test", true),
        ("WWW.example.test:443", true),
        ("example.test:8443", false),
        ("app.example.test", false),
        ("wwwexample.test", false),
        ("www.www.example.test", false),
        ("example.test:99999", false),
        ("", false),
    ] {
        assert_eq!(apex.covers(host), covered, "{host:?}");
    }
    let dev = site("http://lvh.me:8080");
    assert!(dev.covers("lvh.me:8080"));
    assert!(dev.covers("www.lvh.me:8080"));
    assert!(!dev.covers("lvh.me"));
    assert!(!dev.covers("app.lvh.me:8080"));
    assert!(!site("").covers("example.test"));
}

/// Selling plans whose features nothing enforces would hand every buyer's
/// feature to the free tier.
#[test]
fn a_billing_provider_requires_plan_enforcement() {
    let mut cfg = AppConfig::load().expect("load");
    cfg.billing.provider = "paddle".into();
    cfg.quotas.enforce_plan_features = false;
    let refused = cfg.validate_billing().expect_err("enforcement off");
    assert!(refused.to_string().contains("enforce_plan_features"));
    cfg.quotas.enforce_plan_features = true;
    let other = cfg.validate_billing().map_err(|e| e.to_string());
    assert!(!format!("{other:?}").contains("enforce_plan_features"));
}

#[test]
fn a_policy_url_and_its_version_go_together() {
    let mut cfg = AppConfig::load().expect("load");
    cfg.legal = LegalConfig::default();
    assert!(
        cfg.validate_legal().is_ok(),
        "no policies is a valid deployment"
    );

    cfg.legal.terms_url = "https://example.test/terms".into();
    assert!(
        cfg.validate_legal().is_err(),
        "a page without a version records nothing"
    );
    cfg.legal.terms_version = "v2".into();
    assert!(cfg.validate_legal().is_ok());

    cfg.legal.terms_version = " v2".into();
    assert!(cfg.validate_legal().is_err(), "recorded verbatim");
    cfg.legal.terms_version = "v2".into();

    cfg.legal.privacy_version = "v2".into();
    assert!(cfg.validate_legal().is_err(), "a version without its page");
}

#[test]
fn a_policy_url_is_absolute() {
    let mut cfg = AppConfig::load().expect("load");
    cfg.legal = LegalConfig::default();
    for (url, ok) in [
        ("https://example.test/impressum", true),
        ("http://lvh.me:8080/impressum", true),
        ("/impressum", false),
        ("mailto:legal@example.test", false),
    ] {
        cfg.legal.impressum_url = url.into();
        assert_eq!(cfg.validate_legal().is_ok(), ok, "{url:?}");
    }
}

#[test]
fn consent_names_only_the_policies_shown() {
    let legal = LegalConfig {
        terms_url: "https://example.test/terms".into(),
        terms_version: "v2".into(),
        ..LegalConfig::default()
    };
    assert_eq!(
        legal.consent(),
        crate::domain::consent::Consent {
            terms: Some("v2"),
            privacy: None,
        }
    );
}

#[test]
fn a_billing_provider_requires_terms_to_accept() {
    let mut cfg = AppConfig::load().expect("load");
    cfg.billing.provider = "paddle".into();
    cfg.quotas.enforce_plan_features = true;
    cfg.legal = LegalConfig::default();
    let refused = cfg.validate_billing().expect_err("no terms");
    assert!(refused.to_string().contains("legal.terms_url"));
}

#[test]
fn a_disclosure_field_cannot_forge_another_line() {
    let mut cfg = AppConfig::load().expect("load");
    cfg.security.disclosure = DisclosureConfig {
        contact: vec!["mailto:security@example.test".into()],
        ..DisclosureConfig::default()
    };
    assert!(cfg.validate_disclosure().is_ok());
    for bad in [
        "mailto:a@example.test\nCanonical: https://evil.test",
        "http://example.test/report",
        "security@example.test",
        "https://",
        "mailto:",
    ] {
        cfg.security.disclosure.contact = vec![bad.into()];
        assert!(cfg.validate_disclosure().is_err(), "{bad:?}");
    }
    cfg.security.disclosure.contact = vec!["tel:+15550100".into()];
    assert!(cfg.validate_disclosure().is_ok());
    cfg.security.disclosure.acknowledgments = "http://example.test/thanks".into();
    assert!(
        cfg.validate_disclosure().is_err(),
        "acknowledgments must be https"
    );
}

#[test]
fn disclosure_fields_without_a_contact_do_not_boot() {
    let mut cfg = AppConfig::load().expect("load");
    cfg.security.disclosure = DisclosureConfig {
        preferred_languages: "en".into(),
        ..DisclosureConfig::default()
    };
    assert!(cfg.validate_disclosure().is_err());
}

#[test]
fn the_bot_url_cannot_break_the_user_agent() {
    let mut cfg = AppConfig::load().expect("load");
    assert!(
        cfg.validate_http_client().is_ok(),
        "the default links docs/bot.md"
    );
    for bad in [
        "/bot",
        "https://example.test/a bot",
        "https://example.test/bot;x",
        "https://example.test/(bot)",
    ] {
        cfg.http_client.bot_url = bad.into();
        assert!(cfg.validate_http_client().is_err(), "{bad:?}");
    }
    cfg.http_client.bot_url = "https://exämple.test/bot".into();
    assert!(
        cfg.validate_http_client().is_err(),
        "not ASCII, so not a header value"
    );

    cfg.http_client.user_agent = "acme-probe/2".into();
    assert!(
        cfg.validate_http_client().is_ok(),
        "an override leaves bot_url unused"
    );
    cfg.http_client.user_agent = "acme\nX-Injected: 1".into();
    assert!(cfg.validate_http_client().is_err(), "not a header value");
}
