//! Startup credential resolution — fail-closed.
//!
//! The shell authenticates with a mandatory API-key token; there is no
//! anonymous connect. This module resolves the effective `(server,
//! token)` pair from the flags, env, and config, in a fixed precedence:
//!
//! 1. `--profile <name>` (or `BRAIN_PROFILE`) → that profile's server +
//!    token. An unknown name is an error listing the known profiles.
//! 2. `--url` / `BRAIN_URL` → that URL's endpoint + token.
//! 3. `--token` / `BRAIN_TOKEN` → that token, with the server from
//!    `--server` (if explicitly set) else `settings.server` else the
//!    default endpoint.
//! 4. `settings.active_profile` → that profile's server + token.
//! 5. Otherwise → fail. No credential, no connection.
//!
//! The resolver is pure: it takes the loaded [`Config`] and the gathered
//! inputs and returns the resolved credential or a typed error. The
//! caller turns the error into a non-zero exit.

use crate::cli::config::Config;
use crate::parser::command::DEFAULT_SERVER;
use brain_db_sdk::{Auth, BrainUrl, ClientConfig, Endpoint};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSource {
    Flag,
    Environment,
}

#[derive(Debug, Clone, Copy)]
pub struct SourcedInput<'a> {
    pub value: &'a str,
    pub source: InputSource,
}

/// Inputs gathered from the CLI invocation. Keeping them in a struct
/// makes the call site readable and the tests tidy.
#[derive(Debug, Default, Clone)]
pub struct CredentialInputs<'a> {
    /// `--profile <name>` / `BRAIN_PROFILE`.
    pub profile_flag: Option<SourcedInput<'a>>,
    /// `--url` / `BRAIN_URL`.
    pub url: Option<SourcedInput<'a>>,
    /// `--token` / `BRAIN_TOKEN`, already filtered to non-empty.
    pub token: Option<SourcedInput<'a>>,
    /// `--server` only when explicitly set (i.e. differs from the
    /// built-in default). `None` lets the token path fall back to the
    /// persisted setting / default.
    pub server_override: Option<SourcedInput<'a>>,
}

/// Where the resolved credential came from — surfaced in diagnostics
/// and the banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    /// `--profile <name>` / `BRAIN_PROFILE`.
    ProfileFlag { name: String, form: ProfileForm },
    /// `--url` / `BRAIN_URL`.
    Url,
    /// `--token` / `BRAIN_TOKEN`.
    Token,
    /// `settings.active_profile`.
    ActiveProfile { name: String, form: ProfileForm },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileForm {
    ServerToken,
    Url,
}

impl CredentialSource {
    /// Name of the credential profile in play, if a profile was used.
    /// `None` for the bare-token path (no profile name exists).
    #[must_use]
    pub fn profile_name(&self) -> Option<&str> {
        match self {
            CredentialSource::ProfileFlag { name: n, .. }
            | CredentialSource::ActiveProfile { name: n, .. } => Some(n),
            CredentialSource::Url | CredentialSource::Token => None,
        }
    }

    /// Banner/diagnostic label for the active credential source.
    #[must_use]
    pub fn display_name(&self) -> &str {
        match self {
            CredentialSource::ProfileFlag { name: n, .. }
            | CredentialSource::ActiveProfile { name: n, .. } => n,
            CredentialSource::Url => "URL",
            CredentialSource::Token => "(token)",
        }
    }
}

/// The resolved connection credential.
#[derive(Debug, Clone)]
pub struct ResolvedCredential {
    pub server: String,
    pub token: String,
    pub source: CredentialSource,
    pub url_config: Option<ClientConfig>,
    pub namespace: Option<String>,
    pub request_timeout: Option<Duration>,
}

#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("unknown profile '{name}'. known profiles: {}", fmt_known(known))]
    UnknownProfile { name: String, known: Vec<String> },

    #[error("--url conflicts with {flag}: a URL already carries the credential and endpoint; remove either --url or {flag}")]
    UrlConflict { flag: &'static str },

    #[error("invalid connection URL: {0}")]
    Url(#[from] brain_db_sdk::error::BrainError),

    #[error(
        "no credential: pass --token, set BRAIN_TOKEN, or select a profile \
         (\\profile use <name> / [profiles.*] in config)"
    )]
    NoCredential,
}

fn fmt_known(known: &[String]) -> String {
    if known.is_empty() {
        "(none configured)".to_string()
    } else {
        known.join(", ")
    }
}

/// Resolve the effective credential. See the module docs for the
/// precedence. Fail-closed: returns `NoCredential` rather than ever
/// connecting without a token.
pub fn resolve(
    config: &Config,
    inputs: &CredentialInputs<'_>,
) -> Result<ResolvedCredential, CredentialError> {
    // 1. --profile <name> (or BRAIN_PROFILE).
    if let Some(profile) = inputs.profile_flag.filter(|s| !s.value.is_empty()) {
        let name = profile.value;
        let entry = config
            .get_profile(name)
            .map_err(|_| CredentialError::UnknownProfile {
                name: name.to_owned(),
                known: config.profiles().keys().cloned().collect(),
            })?;
        return resolve_profile(
            entry,
            CredentialSource::ProfileFlag {
                name: name.to_owned(),
                form: profile_form(entry),
            },
        );
    }

    // 2. --url / BRAIN_URL. A profile remains authoritative when both are
    // supplied, preserving the established profile precedence.
    let url_is_flag = inputs
        .url
        .map(|s| s.source == InputSource::Flag)
        .unwrap_or(false);
    let token_is_flag = inputs
        .token
        .map(|s| s.source == InputSource::Flag)
        .unwrap_or(false);
    if token_is_flag && url_is_flag {
        return Err(CredentialError::UrlConflict { flag: "--token" });
    }
    // An explicit `--token` outranks a URL that came from the environment, so
    // the URL tier is skipped entirely in that case: a flag beats an
    // environment variable, and only two flags in conflict are an error.
    if !token_is_flag {
        if let Some(url_input) = inputs.url.filter(|s| !s.value.is_empty()) {
            if url_is_flag
                && inputs
                    .server_override
                    .map(|s| s.source == InputSource::Flag)
                    .unwrap_or(false)
            {
                return Err(CredentialError::UrlConflict { flag: "--server" });
            }
            return resolve_url(url_input.value, CredentialSource::Url);
        }
    }

    // 3. --token / BRAIN_TOKEN.
    if let Some(token) = inputs.token.map(|s| s.value) {
        let server = inputs
            .server_override
            .map(|s| s.value.to_owned())
            .or_else(|| config.settings().server.clone())
            .unwrap_or_else(|| DEFAULT_SERVER.to_owned());
        return Ok(ResolvedCredential {
            server,
            token: token.to_owned(),
            source: CredentialSource::Token,
            url_config: None,
            namespace: None,
            request_timeout: None,
        });
    }

    // 3. settings.active_profile.
    if let Some(name) = config.active_profile() {
        // active_profile is validated on write, but a hand-edited file
        // could dangle; surface that as an unknown-profile error.
        let entry = config
            .get_profile(name)
            .map_err(|_| CredentialError::UnknownProfile {
                name: name.to_owned(),
                known: config.profiles().keys().cloned().collect(),
            })?;
        return resolve_profile(
            entry,
            CredentialSource::ActiveProfile {
                name: name.to_owned(),
                form: profile_form(entry),
            },
        );
    }

    // 4. fail-closed.
    Err(CredentialError::NoCredential)
}

fn resolve_url(url: &str, source: CredentialSource) -> Result<ResolvedCredential, CredentialError> {
    let parsed = BrainUrl::parse(url)?;
    if parsed.endpoint() != Endpoint::Wire {
        return Err(CredentialError::Url(brain_db_sdk::error::BrainError::Protocol(
                "brain+https URLs select the HTTP edge, which brain-shell's native wire connection does not support; use a brain:// URL".into(),
            )));
    }
    let (host, port, config) = parsed.clone().into_parts();
    let token = match &config.auth {
        Auth::Token(bytes) => String::from_utf8(bytes.clone()).map_err(|_| {
            CredentialError::Url(brain_db_sdk::error::BrainError::Protocol(
                "connection URL credential is not valid UTF-8".into(),
            ))
        })?,
        // A URL always yields token auth today, but a panic here would turn
        // a future change into a CLI crash, so it is refused instead.
        Auth::Mtls(_) => {
            return Err(CredentialError::Url(brain_db_sdk::error::BrainError::Protocol(
                    "a connection URL produced an mTLS credential, which brain-shell does not support".into(),
                )));
        }
    };
    let server = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    Ok(ResolvedCredential {
        server,
        token,
        source,
        namespace: parsed.namespace().map(str::to_owned),
        request_timeout: parsed.request_timeout(),
        url_config: Some(config),
    })
}

fn profile_form(entry: &crate::cli::config::ProfileEntry) -> ProfileForm {
    if entry.url.is_some() {
        ProfileForm::Url
    } else {
        ProfileForm::ServerToken
    }
}

fn resolve_profile(
    entry: &crate::cli::config::ProfileEntry,
    source: CredentialSource,
) -> Result<ResolvedCredential, CredentialError> {
    if let Some(url) = entry.url.as_deref() {
        return resolve_url(url, source);
    }
    match (entry.server.as_deref(), entry.token.as_deref()) {
        (Some(server), Some(token)) => Ok(ResolvedCredential {
            server: server.to_owned(),
            token: token.to_owned(),
            source,
            url_config: None,
            namespace: None,
            request_timeout: None,
        }),
        _ => Err(CredentialError::NoCredential),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::config::{path_in, Config};
    use tempfile::TempDir;

    fn config_with(profiles: &[(&str, &str, &str)], active: Option<&str>) -> Config {
        let t = TempDir::new().unwrap();
        let mut c = Config::load_or_default_at(&path_in(t.path())).unwrap();
        for (name, server, token) in profiles {
            c.add_profile(name, server, token).unwrap();
        }
        if let Some(a) = active {
            c.set_active_profile(a).unwrap();
        }
        c
    }

    fn flag(value: &str) -> SourcedInput<'_> {
        SourcedInput {
            value,
            source: InputSource::Flag,
        }
    }

    fn env(value: &str) -> SourcedInput<'_> {
        SourcedInput {
            value,
            source: InputSource::Environment,
        }
    }

    #[test]
    fn profile_flag_wins() {
        let c = config_with(&[("work", "10.0.0.1:9090", "tok-work")], Some("work"));
        let r = resolve(
            &c,
            &CredentialInputs {
                profile_flag: Some(flag("work")),
                url: None,
                token: Some(flag("ignored")),
                server_override: Some(flag("9.9.9.9:1")),
            },
        )
        .unwrap();
        assert_eq!(r.server, "10.0.0.1:9090");
        assert_eq!(r.token, "tok-work");
        assert_eq!(
            r.source,
            CredentialSource::ProfileFlag {
                name: "work".into(),
                form: ProfileForm::ServerToken
            }
        );
    }

    #[test]
    fn unknown_profile_flag_errors_with_known_list() {
        let c = config_with(&[("work", "h:1", "t")], None);
        let err = resolve(
            &c,
            &CredentialInputs {
                profile_flag: Some(flag("prod")),
                ..Default::default()
            },
        )
        .unwrap_err();
        match err {
            CredentialError::UnknownProfile { name, known } => {
                assert_eq!(name, "prod");
                assert_eq!(known, vec!["work".to_string()]);
            }
            other => panic!("expected UnknownProfile, got {other:?}"),
        }
    }

    #[test]
    fn token_path_uses_server_override_then_setting_then_default() {
        // override wins
        let c = config_with(&[], None);
        let r = resolve(
            &c,
            &CredentialInputs {
                token: Some(flag("tok")),
                server_override: Some(flag("1.2.3.4:5")),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r.server, "1.2.3.4:5");
        assert_eq!(r.token, "tok");
        assert_eq!(r.source, CredentialSource::Token);

        // setting wins when no override
        let mut c2 = config_with(&[], None);
        c2.set("server", "5.6.7.8:9").unwrap();
        let r2 = resolve(
            &c2,
            &CredentialInputs {
                token: Some(flag("tok")),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r2.server, "5.6.7.8:9");

        // default when neither
        let c3 = config_with(&[], None);
        let r3 = resolve(
            &c3,
            &CredentialInputs {
                token: Some(flag("tok")),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r3.server, DEFAULT_SERVER);
    }

    #[test]
    fn active_profile_used_when_no_flag_or_token() {
        let c = config_with(&[("work", "10.0.0.1:9090", "tok-work")], Some("work"));
        let r = resolve(&c, &CredentialInputs::default()).unwrap();
        assert_eq!(r.server, "10.0.0.1:9090");
        assert_eq!(r.token, "tok-work");
        assert_eq!(
            r.source,
            CredentialSource::ActiveProfile {
                name: "work".into(),
                form: ProfileForm::ServerToken
            }
        );
    }

    #[test]
    fn token_beats_active_profile() {
        let c = config_with(&[("work", "10.0.0.1:9090", "tok-work")], Some("work"));
        let r = resolve(
            &c,
            &CredentialInputs {
                token: Some(flag("override-tok")),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r.token, "override-tok");
        assert_eq!(r.source, CredentialSource::Token);
    }

    #[test]
    fn no_credential_fails_closed() {
        let c = config_with(&[], None);
        let err = resolve(&c, &CredentialInputs::default()).unwrap_err();
        assert!(matches!(err, CredentialError::NoCredential), "got {err:?}");
    }

    #[test]
    fn url_beats_token_and_carries_namespace_and_timeout() {
        let c = config_with(&[], None);
        let r = resolve(&c, &CredentialInputs {
            url: Some(flag("brain://brain_REPLACE_WITH_YOUR_KEY@127.0.0.1:18080/acme?request_timeout_ms=123")),
            token: Some(flag("ignored")),
            ..Default::default()
        }).unwrap_err();
        assert!(matches!(
            r,
            CredentialError::UrlConflict { flag: "--token" }
        ));

        let r = resolve(&c, &CredentialInputs {
            url: Some(flag("brain://brain_REPLACE_WITH_YOUR_KEY@127.0.0.1:18080/acme?request_timeout_ms=123")),
            ..Default::default()
        }).unwrap();
        assert_eq!(r.source, CredentialSource::Url);
        assert_eq!(r.namespace.as_deref(), Some("acme"));
        assert_eq!(r.request_timeout, Some(Duration::from_millis(123)));
    }

    #[test]
    fn profile_beats_url_and_url_conflicts_with_server() {
        let c = config_with(&[("work", "10.0.0.1:9090", "tok-work")], Some("work"));
        let r = resolve(
            &c,
            &CredentialInputs {
                profile_flag: Some(flag("work")),
                url: Some(flag(
                    "brain://brain_REPLACE_WITH_YOUR_KEY@127.0.0.1:18080/acme",
                )),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            r.source,
            CredentialSource::ProfileFlag {
                name: "work".into(),
                form: ProfileForm::ServerToken
            }
        );

        let c = config_with(&[], None);
        let err = resolve(
            &c,
            &CredentialInputs {
                url: Some(flag(
                    "brain://brain_REPLACE_WITH_YOUR_KEY@127.0.0.1:18080/acme",
                )),
                server_override: Some(flag("127.0.0.1:9090")),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            CredentialError::UrlConflict { flag: "--server" }
        ));
    }

    #[test]
    fn explicit_token_beats_environment_url() {
        let c = config_with(&[], None);
        let r = resolve(
            &c,
            &CredentialInputs {
                url: Some(env("brain://brain_ENVAAAABBBBCCCCDDDDEEEE@127.0.0.1:18080")),
                token: Some(flag("explicit-token")),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r.token, "explicit-token");
        assert_eq!(r.source, CredentialSource::Token);
    }

    #[test]
    fn explicit_url_beats_environment_token() {
        let c = config_with(&[], None);
        let r = resolve(
            &c,
            &CredentialInputs {
                url: Some(flag(
                    "brain://brain_FLAGAAAABBBBCCCCDDDDEEE@127.0.0.1:18080",
                )),
                token: Some(env("environment-token")),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r.source, CredentialSource::Url);
        assert_eq!(r.token, "brain_FLAGAAAABBBBCCCCDDDDEEE");
    }

    #[test]
    fn url_profile_resolves_end_to_end_and_retains_form() {
        let t = TempDir::new().unwrap();
        let mut c = Config::load_or_default_at(&path_in(t.path())).unwrap();
        c.set_url_profile(
            "cloud",
            "brain://brain_PROFILEAAAABBBBCCCCDDD@127.0.0.1:18080/acme",
        )
        .unwrap();
        let r = resolve(
            &c,
            &CredentialInputs {
                profile_flag: Some(flag("cloud")),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r.server, "127.0.0.1:18080");
        assert_eq!(r.token, "brain_PROFILEAAAABBBBCCCCDDD");
        assert_eq!(
            r.source,
            CredentialSource::ProfileFlag {
                name: "cloud".into(),
                form: ProfileForm::Url,
            }
        );
        assert_eq!(r.namespace.as_deref(), Some("acme"));
    }
}
