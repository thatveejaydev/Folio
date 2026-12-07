//! Quickdraw web searches: typing a provider's keyword, a space and a query offers to open the
//! site's search for that query in the default browser (`youtube minecraft` → YouTube's results).

use std::path::{Path, PathBuf};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};

/// The default icon (a name from [`crate::prefs::COLLECTION_ICONS`]).
pub const DEFAULT_ICON: &str = "web";
const DEFAULT_ICON_PATH: &str = "icons/globe.svg";

/// Image files a provider's icon can be.
pub const ICON_EXTENSIONS: [&str; 7] = ["png", "jpg", "jpeg", "gif", "bmp", "webp", "ico"];

/// Longest title / keyword (characters).
pub const MAX_TITLE: usize = 60;
pub const MAX_KEYWORD: usize = 30;

/// What a provider shows next to its results.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProviderIcon {
    /// A name from [`crate::prefs::COLLECTION_ICONS`] (unknown names show the globe).
    Builtin(String),
    /// An image file the user picked.
    File(PathBuf),
}

impl Default for ProviderIcon {
    fn default() -> Self {
        ProviderIcon::Builtin(DEFAULT_ICON.into())
    }
}

/// Site logos bundled with Folio, drawn in their own colours (from Simple Icons, CC0, with
/// solid fills; Google's is its four-colour G): (stored name, asset, label).
pub const BRAND_ICONS: [(&str, &str, &str); 5] = [
    ("google", "brands/google.svg", "Google"),
    ("duckduckgo", "brands/duckduckgo.svg", "DuckDuckGo"),
    ("youtube", "brands/youtube.svg", "YouTube"),
    ("github", "brands/github.svg", "GitHub"),
    ("reddit", "brands/reddit.svg", "Reddit"),
];

/// Whether an icon asset is a full-colour site logo (drawn as an image, not tinted).
pub fn is_logo(asset: &str) -> bool {
    asset.starts_with("brands/")
}

/// The bundled logos' SVG data, by asset path.
fn brand_svg(path: &str) -> Option<&'static [u8]> {
    Some(match path {
        "brands/google.svg" => include_bytes!("../assets/brands/google.svg"),
        "brands/duckduckgo.svg" => include_bytes!("../assets/brands/duckduckgo.svg"),
        "brands/youtube.svg" => include_bytes!("../assets/brands/youtube.svg"),
        "brands/github.svg" => include_bytes!("../assets/brands/github.svg"),
        "brands/reddit.svg" => include_bytes!("../assets/brands/reddit.svg"),
        _ => return None,
    })
}

/// The app's assets: the bundled site logos, then gpui-kit's icons.
pub struct Assets;

impl gpui_kit::AssetSource for Assets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        match brand_svg(path) {
            Some(bytes) => Ok(Some(std::borrow::Cow::Borrowed(bytes))),
            None => gpui_kit::assets::AllAssets.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<gpui_kit::SharedString>> {
        gpui_kit::assets::AllAssets.list(path)
    }
}

/// Every built-in icon a provider can have, logos first: (stored name, asset, label).
pub fn icon_choices() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    BRAND_ICONS.into_iter().chain(crate::prefs::COLLECTION_ICONS)
}

impl ProviderIcon {
    fn builtin(&self) -> Option<(&'static str, &'static str, &'static str)> {
        match self {
            ProviderIcon::Builtin(name) => icon_choices().find(|(n, _, _)| n.eq_ignore_ascii_case(name)),
            ProviderIcon::File(_) => None,
        }
    }

    /// The icon asset to draw: the built-in one, or the globe in place of (or while loading) a file.
    pub fn asset(&self) -> &'static str {
        self.builtin().map_or(DEFAULT_ICON_PATH, |(_, path, _)| path)
    }

    pub fn file(&self) -> Option<&Path> {
        match self {
            ProviderIcon::File(p) => Some(p),
            ProviderIcon::Builtin(_) => None,
        }
    }
}

/// Whether a file can be a provider's icon (by its extension).
pub fn is_icon_file(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| ICON_EXTENSIONS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// A site Quickdraw can search: `keyword` + space + query opens `url` with `{q}` replaced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebProvider {
    pub id: u64,
    pub title: String,
    pub keyword: String,
    /// The search address with `{q}` where the query goes.
    pub url: String,
    pub icon: ProviderIcon,
    pub enabled: bool,
}

impl Default for WebProvider {
    fn default() -> Self {
        WebProvider { id: 0, title: String::new(), keyword: String::new(), url: String::new(), icon: ProviderIcon::default(), enabled: true }
    }
}

/// The web searches Folio comes with (added once; see `Prefs::add_default_web_providers`).
/// IDs are 1, 2, … in this order.
pub fn defaults() -> Vec<WebProvider> {
    [
        ("Google", "google", "https://www.google.com/search?q={q}", "google"),
        ("DuckDuckGo", "ddg", "https://duckduckgo.com/?q={q}", "duckduckgo"),
        ("YouTube", "youtube", "https://www.youtube.com/results?search_query={q}", "youtube"),
        ("GitHub", "github", "https://github.com/search?q={q}", "github"),
        ("Reddit", "reddit", "https://www.reddit.com/search/?q={q}", "reddit"),
    ]
    .into_iter()
    .zip(1..)
    .map(|((title, keyword, url, icon), id)| WebProvider {
        id,
        title: title.into(),
        keyword: keyword.into(),
        url: url.into(),
        icon: ProviderIcon::Builtin(icon.into()),
        enabled: true,
    })
    .collect()
}

/// Gives built-in searches added before the site logos existed their logo (once): those still
/// at the default address and the generic icon they came with.
pub fn upgrade_default_icons(providers: &mut [WebProvider]) {
    let old = [("google", "web"), ("duckduckgo", "web"), ("youtube", "video"), ("github", "code"), ("reddit", "people")];
    for d in defaults() {
        let ProviderIcon::Builtin(brand) = &d.icon else { continue };
        let Some((_, generic)) = old.iter().find(|(b, _)| b == brand) else { continue };
        for p in providers.iter_mut().filter(|p| p.url == d.url) {
            if matches!(&p.icon, ProviderIcon::Builtin(n) if n.eq_ignore_ascii_case(generic)) {
                p.icon = d.icon.clone();
            }
        }
    }
}

/// What gets percent-encoded in a query: everything but letters, digits and `-_.~`, so the
/// query can't end the parameter (`&`, `#`), add one (`=`) or change the path (`/`, `?`).
const QUERY: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');

/// The query as UTF-8, percent-encoded (spaces become `%20`, which every site reads as a space).
pub fn encode(q: &str) -> String {
    utf8_percent_encode(q, QUERY).to_string()
}

/// The address to open for `q`: the template with each `{q}` replaced by the encoded query, or
/// the site's home page (`scheme://host/`) for an empty query.
pub fn search_url(template: &str, q: &str) -> String {
    let q = q.trim();
    if q.is_empty() {
        return origin(template);
    }
    template.trim().replace("{q}", &encode(q))
}

/// `https://www.youtube.com/results?…` → `https://www.youtube.com/`.
fn origin(url: &str) -> String {
    let url = url.trim();
    let Some(at) = url.find("://") else { return url.to_string() };
    let rest = &url[at + 3..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    format!("{}{}/", &url[..at + 3], &rest[..end])
}

/// The enabled provider whose keyword starts `query` (case-insensitively, followed by
/// whitespace), and the rest of the query, trimmed (may be empty: "youtube ").
pub fn match_keyword<'a>(query: &'a str, providers: &'a [WebProvider]) -> Option<(&'a WebProvider, &'a str)> {
    let q = query.trim_start();
    let split = q.find(char::is_whitespace)?;
    let (word, rest) = q.split_at(split);
    let word = word.to_lowercase();
    let p = providers.iter().find(|p| p.enabled && !p.keyword.is_empty() && p.keyword.to_lowercase() == word)?;
    Some((p, rest.trim()))
}

/// The result's title: `Search YouTube for “minecraft”`, or `Open YouTube` without a query.
pub fn label(title: &str, q: &str) -> String {
    let q = q.trim();
    if q.is_empty() { format!("Open {title}") } else { format!("Search {title} for “{q}”") }
}

/// Checks a provider from the add / edit dialog against the others (`except`: the one being
/// edited) and returns it tidied up (trimmed fields).
pub fn validate(draft: &WebProvider, others: &[WebProvider], except: Option<u64>) -> Result<WebProvider, String> {
    let title = draft.title.trim();
    if title.is_empty() {
        return Err("Type a title.".into());
    }
    if title.chars().count() > MAX_TITLE {
        return Err(format!("Use at most {MAX_TITLE} characters for the title."));
    }
    let keyword = draft.keyword.trim();
    if keyword.is_empty() {
        return Err("Type a keyword.".into());
    }
    if keyword.chars().any(char::is_whitespace) {
        return Err("The keyword can't contain spaces.".into());
    }
    if keyword.chars().count() > MAX_KEYWORD {
        return Err(format!("Use at most {MAX_KEYWORD} characters for the keyword."));
    }
    if let Some(o) = others.iter().find(|o| Some(o.id) != except && o.keyword.to_lowercase() == keyword.to_lowercase()) {
        return Err(format!("“{}” already uses the keyword “{keyword}”.", o.title));
    }
    let url = draft.url.trim();
    if url.is_empty() {
        return Err("Type the search address.".into());
    }
    let lower = url.to_lowercase();
    let host = lower.strip_prefix("https://").or_else(|| lower.strip_prefix("http://"));
    match host {
        None => return Err("The address must start with https:// or http://.".into()),
        Some(h) if h.is_empty() || h.starts_with(['/', '?', '#', '{']) => return Err("The address needs a website after https://.".into()),
        _ => {}
    }
    if url.chars().any(char::is_whitespace) {
        return Err("The address can't contain spaces.".into());
    }
    if !url.contains("{q}") {
        return Err("Put {q} in the address where the search words go.".into());
    }
    Ok(WebProvider { id: draft.id, title: title.into(), keyword: keyword.into(), url: url.into(), icon: draft.icon.clone(), enabled: draft.enabled })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(id: u64, keyword: &str, enabled: bool) -> WebProvider {
        WebProvider {
            id,
            title: keyword.to_uppercase(),
            keyword: keyword.into(),
            url: format!("https://{keyword}.example/s?q={{q}}"),
            enabled,
            ..Default::default()
        }
    }

    #[test]
    fn keywords_match_case_insensitively_with_a_space() {
        let ps = [provider(1, "yt", true), provider(2, "wiki", false), provider(3, "Ünï", true)];
        let (p, q) = match_keyword("YT minecraft  building ", &ps).unwrap();
        assert_eq!((p.id, q), (1, "minecraft  building"));
        assert_eq!(match_keyword("  yt x", &ps).map(|(p, q)| (p.id, q)), Some((1, "x")));
        assert_eq!(match_keyword("yt ", &ps).map(|(p, q)| (p.id, q)), Some((1, "")));
        assert_eq!(match_keyword("ünï hello", &ps).map(|(p, _)| p.id), Some(3));
        // No space after the keyword, another word, or a disabled provider: no match.
        assert!(match_keyword("yt", &ps).is_none());
        assert!(match_keyword("ytx q", &ps).is_none());
        assert!(match_keyword("wiki rust", &ps).is_none());
        assert!(match_keyword("", &ps).is_none());
    }

    #[test]
    fn queries_are_encoded_into_the_template() {
        let t = "https://www.youtube.com/results?search_query={q}";
        assert_eq!(search_url(t, "minecraft building tutorial"), "https://www.youtube.com/results?search_query=minecraft%20building%20tutorial");
        assert_eq!(search_url(t, "a&b=c#d+e%f/g?h"), "https://www.youtube.com/results?search_query=a%26b%3Dc%23d%2Be%25f%2Fg%3Fh");
        assert_eq!(search_url(t, "日本語"), "https://www.youtube.com/results?search_query=%E6%97%A5%E6%9C%AC%E8%AA%9E");
        assert_eq!(search_url(t, "🎮"), "https://www.youtube.com/results?search_query=%F0%9F%8E%AE");
        assert_eq!(search_url(t, "c-3.p_o~"), "https://www.youtube.com/results?search_query=c-3.p_o~");
        assert_eq!(search_url("https://x.example/{q}?again={q}", "a b"), "https://x.example/a%20b?again=a%20b");
        // An empty query opens the site.
        assert_eq!(search_url(t, "  "), "https://www.youtube.com/");
        assert_eq!(search_url("https://duckduckgo.com?q={q}", ""), "https://duckduckgo.com/");
        assert_eq!(search_url("http://host:8080/#/s/{q}", ""), "http://host:8080/");
    }

    #[test]
    fn labels() {
        assert_eq!(label("YouTube", " minecraft "), "Search YouTube for “minecraft”");
        assert_eq!(label("YouTube", ""), "Open YouTube");
    }

    #[test]
    fn providers_are_validated() {
        let others = [provider(1, "yt", true)];
        let ok = |title: &str, keyword: &str, url: &str| WebProvider { title: title.into(), keyword: keyword.into(), url: url.into(), ..Default::default() };
        let p = validate(&ok(" Wiki ", " w ", " https://en.wikipedia.org/w?search={q} "), &others, None).unwrap();
        assert_eq!((p.title.as_str(), p.keyword.as_str(), p.url.as_str()), ("Wiki", "w", "https://en.wikipedia.org/w?search={q}"));
        assert!(validate(&ok("", "w", "https://a.b/{q}"), &others, None).is_err());
        assert!(validate(&ok("W", "", "https://a.b/{q}"), &others, None).is_err());
        assert!(validate(&ok("W", "two words", "https://a.b/{q}"), &others, None).is_err());
        assert!(validate(&ok("W", "YT", "https://a.b/{q}"), &others, None).unwrap_err().contains("already uses"));
        // Editing the provider that owns the keyword is fine.
        assert!(validate(&ok("W", "YT", "https://a.b/{q}"), &others, Some(1)).is_ok());
        assert!(validate(&ok("W", "w", "https://a.b/search"), &others, None).unwrap_err().contains("{q}"));
        assert!(validate(&ok("W", "w", "ftp://a.b/{q}"), &others, None).is_err());
        assert!(validate(&ok("W", "w", "javascript:{q}"), &others, None).is_err());
        assert!(validate(&ok("W", "w", "https://{q}"), &others, None).is_err());
        assert!(validate(&ok("W", "w", "https://a.b/{q} x"), &others, None).is_err());
        assert!(validate(&ok("W", "w", "HTTP://A.B/?q={q}"), &others, None).is_ok());
    }

    #[test]
    fn older_built_in_searches_get_their_logos() {
        let mut ps = defaults();
        let generic = ["web", "web", "video", "code", "people"];
        for (p, g) in ps.iter_mut().zip(generic) {
            p.icon = ProviderIcon::Builtin(g.into());
        }
        ps[1].icon = ProviderIcon::File(PathBuf::from(r"C:\d.png")); // chosen by the user: kept
        ps[2].keyword = "yt".into(); // a renamed keyword still counts
        ps[3].url = "https://example.com/?q={q}".into(); // a changed address doesn't
        ps.push(WebProvider { url: "https://mine.example/{q}".into(), ..Default::default() });
        upgrade_default_icons(&mut ps);
        let icons: Vec<&str> = ps.iter().map(|p| p.icon.asset()).collect();
        assert_eq!(icons, ["brands/google.svg", "icons/globe.svg", "brands/youtube.svg", "icons/code.svg", "brands/reddit.svg", "icons/globe.svg"]);
        assert!(ps[1].icon.file().is_some());
    }

    #[test]
    fn icons() {
        assert_eq!(ProviderIcon::default().asset(), "icons/globe.svg");
        assert_eq!(ProviderIcon::Builtin("music".into()).asset(), "icons/music.svg");
        assert_eq!(ProviderIcon::Builtin("nope".into()).asset(), "icons/globe.svg");
        assert_eq!(ProviderIcon::Builtin("YouTube".into()).asset(), "brands/youtube.svg");
        assert!(is_logo(ProviderIcon::Builtin("youtube".into()).asset()));
        assert!(!is_logo(ProviderIcon::Builtin("music".into()).asset()));
        // Every logo is bundled, and every built-in search uses one.
        for (_, path, _) in BRAND_ICONS {
            assert!(brand_svg(path).is_some_and(|b| b.starts_with(b"<svg")), "{path}");
        }
        for d in defaults() {
            assert!(d.icon.asset().starts_with("brands/"), "{}", d.title);
        }
        assert!(is_icon_file(Path::new(r"C:\x\yt.PNG")));
        assert!(!is_icon_file(Path::new(r"C:\x\yt.svg")));
        assert!(!is_icon_file(Path::new(r"C:\x\yt")));
    }
}
