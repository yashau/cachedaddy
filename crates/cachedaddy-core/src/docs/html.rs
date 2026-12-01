//! `/openapi`: an `OpenAPI` document as one self-contained HTML page, rendered here from the
//! document itself, so the two cannot differ. No script, no stylesheet or font from elsewhere:
//! deployments run on internal networks, and the page is documentation, not an interface.

use std::fmt::Write as _;

use serde_json::Value;

/// Escapes text for HTML.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Escapes text, setting its `code` spans (between backticks) as code.
fn prose(text: &str) -> String {
    let mut out = String::new();
    for (index, part) in text.split('`').enumerate() {
        if index % 2 == 1 {
            let _ = write!(out, "<code>{}</code>", escape(part));
        } else {
            out.push_str(&escape(part));
        }
    }
    out
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// A link, only to an `http` or `https` URL.
fn link(url: &str, label: &str) -> String {
    if url.starts_with("https://") || url.starts_with("http://") {
        format!("<a href=\"{}\">{}</a>", escape(url), prose(label))
    } else {
        prose(label)
    }
}

/// A schema in a few words: its reference's name, or its type.
fn schema_name(schema: &Value) -> String {
    if let Some(target) = schema.get("$ref").and_then(Value::as_str) {
        let name = target.rsplit('/').next().unwrap_or(target);
        return format!("<a href=\"#schema-{0}\">{0}</a>", escape(name));
    }
    if let Some(options) = schema.get("oneOf").and_then(Value::as_array) {
        return options
            .iter()
            .map(schema_name)
            .collect::<Vec<_>>()
            .join(" or ");
    }
    let kind = match schema.get("type") {
        Some(Value::String(kind)) => escape(kind),
        Some(Value::Array(kinds)) => kinds
            .iter()
            .filter_map(Value::as_str)
            .map(escape)
            .collect::<Vec<_>>()
            .join(" or "),
        _ => String::new(),
    };
    if let Some(items) = schema.get("items") {
        return format!("array of {}", schema_name(items));
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array) {
        let names: Vec<String> = options
            .iter()
            .map(|option| {
                format!(
                    "<code>{}</code>",
                    escape(option.as_str().unwrap_or_default())
                )
            })
            .collect();
        return format!("{kind}: {}", names.join(", "));
    }
    kind
}

const STYLE: &str = "\
:root{color-scheme:light dark;--fg:#1d1d1f;--bg:#fff;--muted:#5f6368;--line:#d9d9de;\
--code:#f3f3f5;--get:#1a7f37;--post:#9a6700;--put:#8250df;--head:#0969da}\
@media (prefers-color-scheme:dark){:root{--fg:#e6e6e6;--bg:#16171a;--muted:#a0a4ab;\
--line:#33353a;--code:#24262b;--get:#4ac26b;--post:#d4a72c;--put:#c297ff;--head:#54aeff}}\
body{margin:0;background:var(--bg);color:var(--fg);font:15px/1.5 system-ui,sans-serif}\
main{max-width:60rem;margin:0 auto;padding:1.5rem 1rem 3rem}\
h1{font-size:1.6rem;margin:.2rem 0}h2{font-size:1.25rem;margin-top:2.2rem;\
border-bottom:1px solid var(--line);padding-bottom:.3rem}h3{font-size:1rem;margin:1.4rem 0 .3rem}\
p,li{color:var(--fg)}.muted{color:var(--muted)}a{color:var(--head)}\
code{background:var(--code);border-radius:4px;padding:.05rem .3rem;\
font:13px ui-monospace,monospace;overflow-wrap:anywhere}\
.op{border:1px solid var(--line);border-radius:8px;padding:.6rem .8rem;margin:.6rem 0}\
.verb{display:inline-block;min-width:3.4rem;font:600 12px ui-monospace,monospace;\
text-transform:uppercase}.get{color:var(--get)}.post{color:var(--post)}.put{color:var(--put)}\
.head{color:var(--head)}table{border-collapse:collapse;width:100%;margin:.4rem 0;font-size:14px}\
th,td{text-align:left;vertical-align:top;border-top:1px solid var(--line);padding:.3rem .4rem}\
th{color:var(--muted);font-weight:600}.wrap{overflow-x:auto}";

/// The page of `spec`, an `OpenAPI` 3.1 document.
#[must_use]
pub fn page(spec: &Value) -> String {
    let info = spec.get("info").cloned().unwrap_or_default();
    let title = text(&info, "title");
    let mut out = String::new();
    let _ = write!(
        out,
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{}</title><style>{STYLE}</style></head><body><main>\n",
        escape(title)
    );
    let _ = writeln!(out, "<h1>{}</h1>", escape(title));
    let _ = writeln!(
        out,
        "<p class=\"muted\">{}. OpenAPI {}; the document itself: <a href=\"openapi.json\">openapi.json</a>.</p>",
        prose(text(&info, "summary")),
        escape(text(spec, "openapi")),
    );
    let _ = writeln!(out, "<p>{}</p>", prose(text(&info, "description")));
    for server in spec
        .get("servers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let _ = writeln!(
            out,
            "<p>Server: <code>{}</code></p>",
            escape(text(server, "url"))
        );
    }
    let paths = spec.get("paths").and_then(Value::as_object);
    for tag in spec
        .get("tags")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let name = text(tag, "name");
        let _ = writeln!(out, "<h2 id=\"tag-{0}\">{0}</h2>", escape(name));
        let _ = writeln!(out, "<p>{}</p>", prose(text(tag, "description")));
        if let Some(docs) = tag.get("externalDocs") {
            let _ = writeln!(
                out,
                "<p class=\"muted\">{}</p>",
                link(text(docs, "url"), text(docs, "description"))
            );
        }
        for (path, item) in paths.into_iter().flatten() {
            for (verb, operation) in item.as_object().into_iter().flatten() {
                let tagged = operation
                    .get("tags")
                    .and_then(Value::as_array)
                    .is_some_and(|tags| tags.iter().any(|t| t.as_str() == Some(name)));
                if tagged {
                    operation_html(&mut out, path, verb, operation);
                }
            }
        }
    }
    if let Some(schemas) = spec
        .pointer("/components/schemas")
        .and_then(Value::as_object)
    {
        out.push_str("<h2 id=\"schemas\">Schemas</h2>\n");
        for (name, schema) in schemas {
            schema_html(&mut out, name, schema);
        }
    }
    if let Some(schemes) = spec
        .pointer("/components/securitySchemes")
        .and_then(Value::as_object)
    {
        out.push_str("<h2 id=\"credentials\">Credentials</h2>\n<ul>\n");
        for (name, scheme) in schemes {
            let _ = writeln!(
                out,
                "<li><code>{}</code>: HTTP <code>{}</code>, {}</li>",
                escape(name),
                escape(text(scheme, "scheme")),
                prose(text(scheme, "description"))
            );
        }
        out.push_str("</ul>\n");
    }
    if let Some(docs) = spec.get("externalDocs") {
        let _ = writeln!(
            out,
            "<p class=\"muted\">{}</p>",
            link(text(docs, "url"), text(docs, "description"))
        );
    }
    out.push_str("</main></body></html>\n");
    out
}

fn operation_html(out: &mut String, path: &str, verb: &str, operation: &Value) {
    let _ = writeln!(
        out,
        "<div class=\"op\"><span class=\"verb {0}\">{0}</span> <code>{1}</code>\
         <div>{2}</div>",
        escape(verb),
        escape(path),
        prose(text(operation, "summary"))
    );
    if operation
        .get("security")
        .and_then(Value::as_array)
        .is_some_and(|options| !options.is_empty())
    {
        let optional = operation
            .get("security")
            .and_then(Value::as_array)
            .is_some_and(|options| {
                options
                    .iter()
                    .any(|o| o.as_object().is_some_and(serde_json::Map::is_empty))
            });
        let _ = writeln!(
            out,
            "<div class=\"muted\">Credentials: <a href=\"#credentials\">{}</a></div>",
            if optional { "optional here" } else { "needed" }
        );
    }
    if let Some(parameters) = operation.get("parameters").and_then(Value::as_array) {
        out.push_str(
            "<div class=\"wrap\"><table><tr><th>Parameter</th><th>In</th><th>Type</th><th>\
             </th></tr>\n",
        );
        for parameter in parameters {
            let _ = writeln!(
                out,
                "<tr><td><code>{}</code>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                escape(text(parameter, "name")),
                if parameter.get("required") == Some(&Value::Bool(true)) {
                    " (required)"
                } else {
                    ""
                },
                escape(text(parameter, "in")),
                parameter
                    .get("schema")
                    .map_or_else(String::new, schema_name),
                prose(text(parameter, "description")),
            );
        }
        out.push_str("</table></div>\n");
    }
    if let Some(responses) = operation.get("responses").and_then(Value::as_object) {
        out.push_str(
            "<div class=\"wrap\"><table><tr><th>Status</th><th>Meaning</th><th>Body</th></tr>\n",
        );
        for (status, response) in responses {
            let body = response
                .get("content")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .map(|(kind, media)| {
                    let schema = media.get("schema").map_or_else(String::new, schema_name);
                    if schema.is_empty() {
                        format!("<code>{}</code>", escape(kind))
                    } else {
                        format!("<code>{}</code>: {schema}", escape(kind))
                    }
                })
                .collect::<Vec<_>>()
                .join("<br>");
            let _ = writeln!(
                out,
                "<tr><td>{}</td><td>{}</td><td>{body}</td></tr>",
                escape(status),
                prose(text(response, "description")),
            );
        }
        out.push_str("</table></div>\n");
    }
    out.push_str("</div>\n");
}

fn schema_html(out: &mut String, name: &str, schema: &Value) {
    let _ = writeln!(
        out,
        "<h3 id=\"schema-{0}\">{0}</h3>\n<p>{1}</p>",
        escape(name),
        prose(text(schema, "description"))
    );
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return;
    };
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    out.push_str("<div class=\"wrap\"><table><tr><th>Field</th><th>Type</th><th></th></tr>\n");
    for (field, property) in properties {
        let _ = writeln!(
            out,
            "<tr><td><code>{}</code>{}</td><td>{}</td><td>{}</td></tr>",
            escape(field),
            if required.contains(&field.as_str()) {
                ""
            } else {
                " (optional)"
            },
            schema_name(property),
            prose(text(property, "description")),
        );
    }
    out.push_str("</table></div>\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_from_the_document_is_escaped() {
        let spec = serde_json::json!({
            "openapi": "3.1.0",
            "info": { "title": "<script>alert(1)</script>", "description": "a `<b>` here" },
            "tags": [{ "name": "x\"y", "externalDocs": { "url": "javascript:alert(1)", "description": "d" } }],
        });
        let page = page(&spec);
        assert!(!page.contains("<script>"), "{page}");
        assert!(page.contains("&lt;script&gt;"));
        assert!(page.contains("<code>&lt;b&gt;</code>"));
        assert!(!page.contains("javascript:"));
        assert!(page.contains("x&quot;y"));
    }
}
