//! Fixed allowlist of web pages the shell may open in the system browser, and of the Windows Settings pages it may
//! open (`open_link`).
//!
//! The UI never passes a URL: it names a [`LinkTarget`] and the shell maps it to one of the constants below.
//! Routes come from docs/02 section 7 (pages seen on 2026-12-23): `/pricing` and `/terms` exist. A privacy
//! page, a help center and a per-recording route in the web app are not confirmed there, so those targets
//! open the site root or the web app root (recorded as a deviation in the leaf report).

use audio_pipeline::ipc::{IpcError, LinkTarget};

use crate::error::invalid_argument;

/// IronMemo web app.
pub const WEB_APP_URL: &str = "https://app.ironmemo.com/";
/// Marketing site root.
pub const SITE_URL: &str = "https://ironmemo.com/";
/// Pricing and credits.
pub const PRICING_URL: &str = "https://ironmemo.com/pricing";
/// Terms of service.
pub const TERMS_URL: &str = "https://ironmemo.com/terms";
/// Privacy policy: route not confirmed, the site root links to it.
pub const PRIVACY_URL: &str = SITE_URL;
/// Help center: route not confirmed, the site root is used.
pub const HELP_URL: &str = SITE_URL;
/// Windows Settings > Privacy & security > Microphone (revision 2, question 10), where microphone access for desktop
/// apps is switched on. A Windows settings URI, not a web page.
pub const MICROPHONE_PRIVACY_SETTINGS_URI: &str = "ms-settings:privacy-microphone";
/// Longest accepted server recording id.
const MAX_REMOTE_ID_LEN: usize = 128;

/// Every URL the shell can open.
pub const ALLOWLIST: &[&str] = &[WEB_APP_URL, SITE_URL, PRICING_URL, TERMS_URL];

/// Every Windows Settings page the shell can open.
pub const SETTINGS_PAGES: &[&str] = &[MICROPHONE_PRIVACY_SETTINGS_URI];

/// `url` is one of the Windows Settings pages (not a web page).
pub fn is_settings_page(url: &str) -> bool {
    SETTINGS_PAGES.contains(&url)
}

/// Server recording ids are opaque tokens of letters, digits, `-` and `_`.
pub fn is_valid_remote_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_REMOTE_ID_LEN && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The URL for a link target. `Recording` validates the id and opens the web app (its recording route is
/// not part of the documented surface yet).
pub fn url_for(target: &LinkTarget) -> Result<&'static str, IpcError> {
    match target {
        LinkTarget::WebApp => Ok(WEB_APP_URL),
        LinkTarget::Recording { remote_id } => {
            if is_valid_remote_id(remote_id) {
                Ok(WEB_APP_URL)
            } else {
                Err(invalid_argument("remoteId is not a valid recording id"))
            }
        }
        LinkTarget::Pricing => Ok(PRICING_URL),
        LinkTarget::Privacy => Ok(PRIVACY_URL),
        LinkTarget::Terms => Ok(TERMS_URL),
        LinkTarget::Help => Ok(HELP_URL),
        LinkTarget::MicrophonePrivacySettings => Ok(MICROPHONE_PRIVACY_SETTINGS_URI),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_link_uses_fixed_allowlist() {
        let targets = [
            LinkTarget::WebApp,
            LinkTarget::Recording { remote_id: "rec_01HZX-9".into() },
            LinkTarget::Pricing,
            LinkTarget::Privacy,
            LinkTarget::Terms,
            LinkTarget::Help,
        ];
        for target in &targets {
            let url = url_for(target).expect("allowed target");
            assert!(ALLOWLIST.contains(&url), "{url} is not in the allowlist");
            let parsed = url::Url::parse(url).unwrap();
            assert_eq!(parsed.scheme(), "https");
            assert!(matches!(parsed.host_str(), Some("ironmemo.com" | "app.ironmemo.com")));
            assert!(parsed.query().is_none());
        }
        assert_eq!(url_for(&LinkTarget::Pricing).unwrap(), "https://ironmemo.com/pricing");
        assert_eq!(url_for(&LinkTarget::Terms).unwrap(), "https://ironmemo.com/terms");

        let hostile = ["", "../../etc", "a?b=c", "x y", "https://evil.example", &"z".repeat(129), "id#frag", "ид"];
        for id in hostile {
            let target = LinkTarget::Recording { remote_id: id.to_string() };
            assert!(url_for(&target).is_err(), "remote id {id:?} must be rejected");
        }
        let json: LinkTarget = serde_json::from_str(r#"{"kind":"recording","remoteId":"abc123"}"#).unwrap();
        assert_eq!(url_for(&json).unwrap(), WEB_APP_URL, "the id never becomes part of the URL");
    }

    #[test]
    fn the_microphone_privacy_target_opens_only_that_settings_page() {
        let uri = url_for(&LinkTarget::MicrophonePrivacySettings).unwrap();
        assert_eq!(uri, "ms-settings:privacy-microphone");
        assert!(is_settings_page(uri) && !ALLOWLIST.contains(&uri));
        for web in ALLOWLIST {
            assert!(!is_settings_page(web), "{web} is a web page");
        }
        let json: LinkTarget = serde_json::from_str(r#"{"kind":"microphonePrivacySettings"}"#).unwrap();
        assert_eq!(url_for(&json).unwrap(), MICROPHONE_PRIVACY_SETTINGS_URI);
    }
}
