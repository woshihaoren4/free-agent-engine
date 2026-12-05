use std::{
    ffi::OsString,
    fmt,
    path::{Path, PathBuf},
};

pub(crate) const SERVER_TOKEN_ENV: &str = "FAE_SERVER_TOKEN";
pub(crate) const TUI_TOKEN_ENV: &str = "FAE_TUI_TOKEN";
pub(crate) const SERVER_TOKEN_FILE: &str = "server/server.token";

#[derive(Clone)]
pub(crate) struct TokenArgument(OsString);

impl From<OsString> for TokenArgument {
    fn from(value: OsString) -> Self {
        Self(value)
    }
}

impl fmt::Debug for TokenArgument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

#[derive(Clone)]
pub(crate) struct Token(String);

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Token {
    pub(crate) fn parse(value: OsString, source: &str) -> anyhow::Result<Self> {
        let invalid = || {
            anyhow::anyhow!("{source} must contain a nonempty token of visible ASCII characters")
        };
        let value = value.into_string().map_err(|_| invalid())?;
        // FAE compares the full Authorization header; the shared key is opaque.
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(invalid());
        }
        Ok(Self(value))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug)]
pub(crate) enum TokenSource {
    Fixed(Token),
    File(PathBuf),
}

impl TokenSource {
    pub(crate) fn tui(
        flag: Option<TokenArgument>,
        fallback_home: impl FnOnce() -> anyhow::Result<PathBuf>,
    ) -> anyhow::Result<Self> {
        Self::resolve_tui(
            flag.map(|flag| flag.0),
            || std::env::var_os(TUI_TOKEN_ENV),
            fallback_home,
        )
    }

    fn resolve_tui(
        flag: Option<OsString>,
        env: impl FnOnce() -> Option<OsString>,
        fallback_home: impl FnOnce() -> anyhow::Result<PathBuf>,
    ) -> anyhow::Result<Self> {
        if let Some(value) = flag {
            return Ok(Self::Fixed(Token::parse(value, "--token")?));
        }
        if let Some(value) = env() {
            return Ok(Self::Fixed(Token::parse(value, TUI_TOKEN_ENV)?));
        }
        Ok(Self::server_file(&fallback_home()?))
    }

    pub(crate) fn server_file(home: &Path) -> Self {
        Self::File(home.join(SERVER_TOKEN_FILE))
    }

    pub(crate) async fn load(&self) -> anyhow::Result<Token> {
        match self {
            Self::Fixed(token) => Ok(token.clone()),
            Self::File(path) => {
                let value = tokio::fs::read_to_string(path)
                    .await
                    .map_err(|error| crate::server::lifecycle::runtime_file_error(path, error))?;
                Token::parse(
                    value.trim().into(),
                    &format!("Token file {}", path.display()),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_rejects_whitespace_and_control_characters() {
        for value in [
            "",
            "key with spaces",
            " leading",
            "key\tpart",
            "key\r\nheader",
        ] {
            assert!(Token::parse(value.into(), "token").is_err());
        }
    }

    #[tokio::test]
    async fn tui_selects_only_the_first_configured_source() -> anyhow::Result<()> {
        let no_file = || anyhow::bail!("file should not be selected");
        let selected =
            TokenSource::resolve_tui(Some("flag".into()), || panic!("env read"), no_file)?;
        assert_eq!(selected.load().await?.as_str(), "flag");
        let selected = TokenSource::resolve_tui(None, || Some("env".into()), no_file)?;
        assert_eq!(selected.load().await?.as_str(), "env");
        assert!(
            TokenSource::resolve_tui(None, || Some("".into()), no_file)
                .unwrap_err()
                .to_string()
                .contains(TUI_TOKEN_ENV)
        );
        assert!(matches!(
            TokenSource::resolve_tui(None, || None, || Ok(PathBuf::from("profile")))?,
            TokenSource::File(path) if path == Path::new("profile").join(SERVER_TOKEN_FILE)
        ));
        Ok(())
    }
}
