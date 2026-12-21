// SPDX-License-Identifier: AGPL-3.0-or-later
//! `plugin://` URLs (#239, `docs/plugin-api.md` §11).
//!
//! A scene stores `plugin://duplexchat/overlay?size=22`, not the port duplexchat happened to
//! get. The engine resolves it against the `base_url` the plugin sent in `plugin.hello` when
//! the browser source loads: the path and query pass through as written, so that one
//! becomes `http://127.0.0.1:3131/overlay?size=22`.
//!
//! The engine never adds its own token to a plugin URL.

/// The scheme, with its `://`.
pub const SCHEME: &str = "plugin://";

/// Where running plugins serve HTTP: the `base_url` from each one's `plugin.hello`.
pub trait BaseUrls: Send + Sync {
    /// The plugin's `base_url`, or why there isn't one (not installed, not running, never
    /// sent one). The reason is shown on the source.
    fn base_url(&self, plugin: &str) -> Result<String, String>;
}

/// `plugin://<id>/<rest>` split into the id and the rest (`/overlay?size=22`, possibly
/// empty). `None` if `url` isn't a plugin URL.
pub fn split(url: &str) -> Option<(&str, &str)> {
    let tail = url
        .get(..SCHEME.len())
        .filter(|s| s.eq_ignore_ascii_case(SCHEME))
        .map(|_| &url[SCHEME.len()..])?;
    let end = tail.find(['/', '?', '#']).unwrap_or(tail.len());
    Some((&tail[..end], &tail[end..]))
}

/// Whether `url` is a `plugin://` URL.
pub fn is_plugin_url(url: &str) -> bool {
    split(url).is_some()
}

/// The URL a source with `url` should open. Anything that isn't a `plugin://` URL comes back
/// as it is. A plugin URL needs `urls` and a running plugin with a `base_url`; otherwise the
/// error says why, and the source fails like any browser source that can't load.
pub fn resolve(url: &str, urls: Option<&dyn BaseUrls>) -> Result<String, String> {
    let Some((id, rest)) = split(url) else {
        return Ok(url.to_string());
    };
    if !crate::plugins::valid_id(id) {
        return Err(format!("`{url}` doesn't name a plugin"));
    }
    let urls = urls.ok_or_else(|| format!("plugin `{id}` isn't running"))?;
    let base = urls.base_url(id)?;
    Ok(join(&base, rest))
}

/// `base` (`http://127.0.0.1:3131`, maybe with a path or a trailing `/`) and `rest`
/// (`/overlay?size=22`, `?x=1` or empty) as one URL.
fn join(base: &str, rest: &str) -> String {
    let base = base.trim_end_matches('/');
    if rest.starts_with('/') {
        format!("{base}{rest}")
    } else {
        format!("{base}/{rest}")
    }
}

/// `url` with a renamed plugin's old id swapped for its new one
/// ([`crate::plugins::RENAMED`]): `plugin://duplexchat/overlay` becomes
/// `plugin://chatwright/overlay`. `None` when there's nothing to change.
pub fn renamed(url: &str) -> Option<String> {
    let (id, rest) = split(url)?;
    let now = crate::plugins::canonical_plugin_id(id);
    (now != id).then(|| format!("{SCHEME}{now}{rest}"))
}

/// The `plugin://` URL for a path a plugin serves: `plugin://duplexchat/overlay`.
pub fn url(plugin: &str, path: &str) -> String {
    format!("{SCHEME}{plugin}/{}", path.trim_start_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(&'static str, &'static str);
    impl BaseUrls for Fixed {
        fn base_url(&self, plugin: &str) -> Result<String, String> {
            if plugin == self.0 {
                Ok(self.1.into())
            } else {
                Err(format!("no plugin `{plugin}` is installed"))
            }
        }
    }

    #[test]
    fn resolves_against_base_url_keeping_path_and_query() {
        let urls = Fixed("duplexchat", "http://127.0.0.1:3131");
        assert_eq!(
            resolve("plugin://duplexchat/overlay?size=22", Some(&urls)).unwrap(),
            "http://127.0.0.1:3131/overlay?size=22"
        );
        assert_eq!(
            resolve("plugin://duplexchat/a/b#frag", Some(&urls)).unwrap(),
            "http://127.0.0.1:3131/a/b#frag"
        );
        assert_eq!(
            resolve("plugin://duplexchat", Some(&urls)).unwrap(),
            "http://127.0.0.1:3131/"
        );
        assert_eq!(
            resolve("plugin://duplexchat?x=1", Some(&urls)).unwrap(),
            "http://127.0.0.1:3131/?x=1"
        );
        let slash = Fixed("duplexchat", "http://127.0.0.1:3131/");
        assert_eq!(
            resolve("PLUGIN://duplexchat/overlay", Some(&slash)).unwrap(),
            "http://127.0.0.1:3131/overlay"
        );
    }

    #[test]
    fn other_urls_pass_through() {
        for u in [
            "http://127.0.0.1:3131/overlay",
            "about:blank",
            "file:///x.html",
            "plugin:/x",
        ] {
            assert_eq!(resolve(u, None).unwrap(), u);
        }
    }

    #[test]
    fn unknown_or_down_plugin_is_an_error() {
        let urls = Fixed("duplexchat", "http://127.0.0.1:3131");
        let e = resolve("plugin://echo/card", Some(&urls)).unwrap_err();
        assert!(e.contains("echo"), "{e}");
        let e = resolve("plugin://duplexchat/overlay", None).unwrap_err();
        assert!(e.contains("isn't running"), "{e}");
        let e = resolve("plugin://Bad Id/x", Some(&urls)).unwrap_err();
        assert!(e.contains("doesn't name a plugin"), "{e}");
    }

    #[test]
    fn builds_urls() {
        assert_eq!(url("duplexchat", "/overlay"), "plugin://duplexchat/overlay");
        assert_eq!(url("echo", "card"), "plugin://echo/card");
        assert_eq!(split("plugin://echo/card?x"), Some(("echo", "/card?x")));
        assert!(!is_plugin_url("https://example.com"));
    }

    #[test]
    fn renamed_plugin_urls_take_the_new_id() {
        assert_eq!(
            renamed("plugin://duplexchat/overlay?size=22").as_deref(),
            Some("plugin://chatwright/overlay?size=22")
        );
        assert_eq!(
            renamed("plugin://duplexchat").as_deref(),
            Some("plugin://chatwright")
        );
        assert_eq!(renamed("plugin://chatwright/overlay"), None);
        assert_eq!(renamed("plugin://echo/card"), None);
        assert_eq!(renamed("http://127.0.0.1:3131/overlay"), None);
    }
}
