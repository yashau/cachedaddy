//! `/llms.txt`, in the llmstxt.org format: an H1 title, a blockquote summary, then free text
//! without headings (here each cache, its URL, its credentials and its clients' settings), then
//! H2 sections that only list links.

use std::fmt::Write as _;

use cachedaddy_api::ClientSetting;

use super::{Access, REPOSITORY, Shown, View, docs_page};

/// The `/llms.txt` of `view`.
#[must_use]
pub fn llms_txt(view: &View) -> String {
    let origin = view.origin();
    let mut out = String::new();
    let _ = writeln!(out, "# cachedaddy at {}\n", view.authority);
    let count = match view.caches.len() {
        1 => "one cache".to_owned(),
        n => format!("{n} caches"),
    };
    let _ = writeln!(
        out,
        "> A read-through caching proxy for CI/CD: {count} of packages, images and downloads on \
         this host, each fetched once from its upstream and then served from the cache's own \
         storage. Point each client's standard setting at a cache's URL below; nothing else \
         changes.\n"
    );
    out.push_str(
        "Artefacts are verified against the digests their ecosystem publishes and never \
         altered, so clients still verify end to end; indexes are fresh for a short time, then \
         revalidated. Every cache is read-only but a GitHub Actions cache, which CI writes to. \
         Credentials go to this cache only, never upstream.\n\n",
    );
    if view.withheld {
        out.push_str(
            "More caches on this host need credentials: ask for this document with them to see \
             those too.\n\n",
        );
    }
    for shown in &view.caches {
        cache(&mut out, view, shown);
    }
    out.push_str("## Documentation\n\n");
    if view.docs.openapi {
        let _ = writeln!(
            out,
            "- [OpenAPI document]({origin}/openapi.json): this host's caches and the paths each \
             answers, OpenAPI 3.1 JSON"
        );
        let _ = writeln!(
            out,
            "- [API reference]({origin}/openapi): the same document as a page"
        );
    }
    let mut seen = Vec::new();
    for shown in &view.caches {
        let (base, _) = shown.bases(&view.scheme, &view.authority);
        let description = shown.describe(&base);
        if description.reference.is_empty() || seen.contains(&description.reference) {
            continue;
        }
        seen.push(description.reference);
        let _ = writeln!(
            out,
            "- [{}]({}): its layout, freshness and every client's settings",
            description.title,
            docs_page(description.reference),
        );
    }
    out.push_str("\n## Optional\n\n");
    let _ = writeln!(
        out,
        "- [cachedaddy]({REPOSITORY}): the project, its source and its README"
    );
    let _ = writeln!(
        out,
        "- [Documentation]({}): every ecosystem, setting and operation",
        docs_page("index"),
    );
    let _ = writeln!(
        out,
        "- [Client authentication]({}): how each client sends a credential",
        docs_page("security/client-authentication"),
    );
    out
}

/// One cache's item.
fn cache(out: &mut String, view: &View, shown: &Shown) {
    let (base, aliases) = shown.bases(&view.scheme, &view.authority);
    let description = shown.describe(&base);
    let route = &shown.route;
    let _ = writeln!(
        out,
        "- **{}**: {}, at `{}/`",
        route.name.as_str(),
        description.title,
        base.url()
    );
    if !aliases.is_empty() {
        let names: Vec<String> = aliases
            .iter()
            .map(|alias| format!("`{}/`", alias.url()))
            .collect();
        let _ = writeln!(out, "  - Also answers as {}.", names.join(", "));
    }
    let credentials = match shown.access {
        Access::Open => "none needed.".to_owned(),
        Access::Anonymous => format!(
            "none needed from your address; elsewhere {}.",
            schemes(shown)
        ),
        Access::Credentials if route.anonymous_from.is_empty() => format!("{}.", schemes(shown)),
        Access::Credentials => format!("{}; some networks need none.", schemes(shown)),
    };
    let _ = writeln!(out, "  - Credentials: {credentials}");
    for setting in &description.clients {
        item(out, setting);
    }
    if shown.access != Access::Open {
        for setting in &description.credentials {
            item(out, setting);
        }
    }
    out.push('\n');
}

/// What a cache with client authentication takes, by its schemes, as clients send it.
fn schemes(shown: &Shown) -> String {
    let mut kinds: Vec<&str> = Vec::new();
    for (_, scheme) in &shown.route.auth {
        let kind = scheme.describe();
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    format!(
        "needed: {}, sent as HTTP `Basic` (user name and password) or `Bearer` (cargo sends its \
         token bare); in the settings below, `ci` stands for the user name and `$TOKEN` for the \
         token or password",
        kinds.join(", or ")
    )
}

/// One setting, as a nested item: inline code for one line, else a fenced block.
fn item(out: &mut String, setting: &ClientSetting) {
    let place = setting
        .file
        .as_deref()
        .map_or_else(String::new, |file| format!(", in `{file}`"));
    if setting.setting.contains('\n') {
        let _ = writeln!(out, "  - {}{place}:\n", setting.client);
        let _ = writeln!(out, "    ```");
        for line in setting.setting.lines() {
            if line.is_empty() {
                out.push('\n');
            } else {
                let _ = writeln!(out, "    {line}");
            }
        }
        let _ = writeln!(out, "    ```");
    } else {
        let _ = writeln!(
            out,
            "  - {}{place}: {}",
            setting.client,
            code(&setting.setting)
        );
    }
}

/// `text` as inline code, with a longer fence when it holds a backtick.
fn code(text: &str) -> String {
    if text.contains('`') {
        format!("`` {text} ``")
    } else {
        format!("`{text}`")
    }
}
