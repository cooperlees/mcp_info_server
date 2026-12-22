use std::sync::LazyLock;

use htmd::HtmlToMarkdown;
use htmd::options::{NestingDepthLimit, Options};
use scraper::{Html, Node, Selector, StrTendril};

use crate::state::AppError;

static DECORATIVE_IMG: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("img").expect("valid selector"));
static GOOGLE_REDIRECT_LINK: LazyLock<Selector> = LazyLock::new(|| {
    Selector::parse(r#"a[href^="https://www.google.com/url"]"#).expect("valid selector")
});
static STYLED: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("[style]").expect("valid selector"));

/// Deepest element nesting the converter will walk. Real blog posts and the
/// resume nest a few dozen levels at most; the default (`Unlimited`) recurses
/// once per level, and somewhere between 1,200 and 2,000 levels that
/// overflows the 2 MiB stack of a `spawn_blocking` thread - a stack overflow
/// aborts the whole process rather than panicking, so one pathological page
/// would take the server down. 256 is generous for real content and far
/// below the crash point.
const MAX_NESTING_DEPTH: usize = 256;

/// One shared converter, built once. `bare_pre_as_code_block` (htmd 0.7+)
/// fences bare `<pre>` blocks (the old WordPress classic-editor markup for
/// config snippets: NX-OS/Quagga BGP configs, ipf rules, a hand-drawn ASCII
/// table) instead of flattening them into prose that Markdown renderers
/// then reflow, losing indentation and reading `<FILE>` as an HTML tag.
/// `nesting_depth_limit` (htmd 0.8+) rejects anything deeper than
/// [`MAX_NESTING_DEPTH`] with an error (surfacing as
/// `AppError::HtmlConvert`) rather than silently truncating the content.
static CONVERTER: LazyLock<HtmlToMarkdown> = LazyLock::new(|| {
    HtmlToMarkdown::builder()
        .options(Options {
            bare_pre_as_code_block: true,
            nesting_depth_limit: NestingDepthLimit::Error(MAX_NESTING_DEPTH),
            ..Options::default()
        })
        .build()
});

/// Convert an HTML fragment to Markdown, first dropping any `display: none`
/// elements. WordPress content is the motivating case: some posts on this
/// site embed a hidden div holding the raw, HTML-entity-escaped Markdown
/// source (a side effect of the site's Markdown-rendering plugin) right next
/// to the real, visible rendered content — without this, that hidden source
/// shows up verbatim (with escaped `<tags>`) at the top of every converted
/// post.
pub fn html_to_markdown(html: &str) -> Result<String, AppError> {
    let mut document = Html::parse_fragment(html);
    strip_hidden_elements(&mut document);
    Ok(CONVERTER.convert(document.root_element().inner_html())?)
}

/// Remove elements with an inline `display: none` style, in place.
pub fn strip_hidden_elements(document: &mut Html) {
    let ids: Vec<_> = document
        .select(&STYLED)
        .filter(|el| {
            el.value().attr("style").is_some_and(|style| {
                style
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect::<String>()
                    .to_lowercase()
                    .contains("display:none")
            })
        })
        .map(|el| el.id())
        .collect();

    for id in ids {
        if let Some(mut node) = document.tree.get_mut(id) {
            node.detach();
        }
    }
}

/// Remove `<img>` tags whose `src` is a `data:` URI (decorative spacers), in place.
pub fn strip_decorative_images(document: &mut Html) {
    let ids: Vec<_> = document
        .select(&DECORATIVE_IMG)
        .filter(|el| {
            el.value()
                .attr("src")
                .is_some_and(|src| src.starts_with("data:"))
        })
        .map(|el| el.id())
        .collect();

    for id in ids {
        if let Some(mut node) = document.tree.get_mut(id) {
            node.detach();
        }
    }
}

/// Rewrite Google's `/url?q=<real>&sa=...` redirect wrapper links to their real target, in place.
pub fn unwrap_google_redirect_links(document: &mut Html) {
    let ids: Vec<_> = document
        .select(&GOOGLE_REDIRECT_LINK)
        .map(|el| el.id())
        .collect();

    for id in ids {
        let Some(mut node) = document.tree.get_mut(id) else {
            continue;
        };
        let Node::Element(element) = node.value() else {
            continue;
        };
        let Some((_, href)) = element.attrs.iter_mut().find(|(k, _)| &*k.local == "href") else {
            continue;
        };
        let Ok(parsed) = url::Url::parse(href) else {
            continue;
        };
        let Some((_, real)) = parsed.query_pairs().find(|(k, _)| k == "q") else {
            continue;
        };
        *href = StrTendril::from(real.as_ref());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_to_markdown_converts_basic_tags() {
        let md = html_to_markdown("<h2>Hi</h2><p>there</p>").unwrap();
        assert_eq!(md, "## Hi\n\nthere");
    }

    #[test]
    fn html_to_markdown_leaves_code_blocks_unescaped() {
        // htmd 0.6 backslash-escapes `$`, `&`, `~` etc. in prose for CommonMark
        // round-trip safety; code blocks must stay verbatim so shell snippets
        // in posts remain copy-pasteable.
        let md =
            html_to_markdown("<pre><code>echo $HOME &amp;&amp; ls ~/x_y</code></pre>").unwrap();
        assert!(md.contains("echo $HOME && ls ~/x_y"), "got: {md}");
    }

    /// Run `html_to_markdown` on a thread with the same 2 MiB stack tokio
    /// gives `spawn_blocking` threads, where the real conversions run.
    fn convert_on_blocking_sized_stack(html: String) -> Result<String, AppError> {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || html_to_markdown(&html))
            .unwrap()
            .join()
            .unwrap()
    }

    #[test]
    fn html_to_markdown_rejects_pathological_nesting_without_overflowing() {
        // Without the depth limit this aborts the test binary with a stack
        // overflow (not a catchable panic) at a few thousand levels.
        let depth = 2_000;
        let html = format!(
            "{}x{}",
            "<div><b>".repeat(depth),
            "</b></div>".repeat(depth)
        );
        let err = convert_on_blocking_sized_stack(html).unwrap_err();
        assert!(matches!(err, AppError::HtmlConvert(_)), "got: {err:?}");
    }

    #[test]
    fn html_to_markdown_allows_realistic_nesting() {
        // Comfortably deeper than anything real (Google Doc tables, nested
        // lists), but under MAX_NESTING_DEPTH.
        let depth = 100;
        let html = format!("{}deep{}", "<div>".repeat(depth), "</div>".repeat(depth));
        let md = convert_on_blocking_sized_stack(html).unwrap();
        assert_eq!(md, "deep");
    }

    #[test]
    fn html_to_markdown_fences_bare_pre_blocks() {
        // Old classic-editor posts wrap config snippets in a bare `<pre>`
        // with no `<code>`; they must come out fenced and verbatim, with
        // indentation and `<placeholder>` text intact.
        let md = html_to_markdown(
            "<p>Config:</p><pre>router bgp 65170\n  router-id 69.69.69.70\nrpm -qf &lt;FILE&gt;</pre>",
        )
        .unwrap();
        assert!(
            md.contains("```\nrouter bgp 65170\n  router-id 69.69.69.70\nrpm -qf <FILE>\n```"),
            "got: {md}"
        );
    }

    #[test]
    fn html_to_markdown_drops_hidden_source_div() {
        // Mirrors the real cooperlees.com markdown plugin's markup: a hidden
        // div holding the escaped raw source, alongside the real rendered
        // content.
        let html = concat!(
            r#"<div class="gfmr-markdown-container">"#,
            r#"<div class="gfmr-markdown-source" style="display: none;">&lt;h1&gt;Title&lt;/h1&gt;</div>"#,
            r#"<div class="gfmr-markdown-rendered"><h1>Title</h1><p>Real content.</p></div>"#,
            r#"</div>"#,
        );
        let md = html_to_markdown(html).unwrap();
        assert_eq!(md, "# Title\n\nReal content.");
        assert!(!md.contains(r"\<h1\>"));
    }

    #[test]
    fn strip_hidden_elements_ignores_visible_inline_styles() {
        let mut doc = Html::parse_fragment(r#"<p style="color: red;">Visible</p>"#);
        strip_hidden_elements(&mut doc);
        assert!(doc.root_element().inner_html().contains("Visible"));
    }

    #[test]
    fn strip_decorative_images_removes_data_uri_imgs_only() {
        let mut doc = Html::parse_fragment(
            r#"<p><img src="data:image/gif;base64,AAAA"><img src="https://example.com/real.png"></p>"#,
        );
        strip_decorative_images(&mut doc);
        let remaining = doc.root_element().inner_html();
        assert!(!remaining.contains("data:"));
        assert!(remaining.contains("https://example.com/real.png"));
    }

    #[test]
    fn unwrap_google_redirect_links_extracts_real_target() {
        let mut doc = Html::parse_fragment(
            r#"<a href="https://www.google.com/url?q=https://example.com/real&amp;sa=D&amp;ust=123">link</a>"#,
        );
        unwrap_google_redirect_links(&mut doc);
        let cleaned = doc.root_element().inner_html();
        assert!(cleaned.contains(r#"href="https://example.com/real""#));
        assert!(!cleaned.contains("google.com"));
    }

    #[test]
    fn unwrap_google_redirect_links_leaves_normal_links_untouched() {
        let mut doc = Html::parse_fragment(r#"<a href="https://example.com/plain">link</a>"#);
        unwrap_google_redirect_links(&mut doc);
        let cleaned = doc.root_element().inner_html();
        assert!(cleaned.contains(r#"href="https://example.com/plain""#));
    }
}
