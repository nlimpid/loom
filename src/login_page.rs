//! The page a person opens to sign a server in.
//!
//! `/` lists every server and its auth state, read from the database.
//! `/login/<name>` starts the browser step and redirects to the
//! authorization server's own consent page. `/callback` is where that
//! page comes back to.

use crate::store::ServerStatus;

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn page(title: &str, body: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<style>
  :root {{ color-scheme: light dark; }}
  body {{ font: 16px/1.5 ui-sans-serif, system-ui, sans-serif; margin: 0; background: #f6f5f2; color: #1c1917; }}
  @media (prefers-color-scheme: dark) {{ body {{ background: #1c1917; color: #f6f5f2; }} }}
  main {{ max-width: 40rem; margin: 3rem auto; padding: 0 1.25rem; }}
  h1 {{ font-size: 1.35rem; font-weight: 600; margin: 0 0 1rem; }}
  table {{ border-collapse: collapse; width: 100%; }}
  td {{ padding: .45rem .4rem; vertical-align: baseline; border-top: 1px solid #d6d3cd; }}
  .name {{ font-weight: 600; }}
  .muted {{ opacity: .65; }}
  a.button {{ display: inline-block; background: #5e6ad2; color: white; text-decoration: none; padding: .35rem .8rem; border-radius: 6px; font-weight: 600; }}
  a.address {{ display: block; margin-top: .8rem; overflow-wrap: anywhere; word-break: break-all; }}
  .signed-in {{ color: #0f7b3a; }}
  .expired {{ color: #b54708; }}
  .failed {{ color: #b42318; }}
</style>
<main>
<h1>{title}</h1>
{body}
</main>"#
    )
}

pub fn status_page(servers: &[ServerStatus]) -> String {
    if servers.is_empty() {
        return page(
            "loom",
            "<p>No servers. Add one with <code>loom server add-url &lt;name&gt; &lt;url&gt;</code> and reload this page.</p>",
        );
    }
    let mut rows = String::new();
    for server in servers {
        let name = html_escape(&server.name);
        let url = html_escape(&server.url);
        let (state, action) = match server.auth.as_str() {
            "signed-in" => {
                let tools = server.tools.unwrap_or(0);
                let expiry = expiry_label(server.expires_at);
                (
                    format!(r#"<span class="signed-in">signed in, {tools} tools</span> {expiry}"#),
                    format!(r#"<a class="button" href="/login/{name}">Sign in again</a>"#),
                )
            }
            "pending" => (
                "waiting for the browser".into(),
                format!(r#"<a class="button" href="/login/{name}">Open again</a>"#),
            ),
            "failed" => {
                let why = html_escape(server.error.as_deref().unwrap_or("the login failed"));
                (
                    format!(
                        r#"<span class="failed">failed</span> <span class="muted">{why}</span>"#
                    ),
                    format!(r#"<a class="button" href="/login/{name}">Try again</a>"#),
                )
            }
            _ => (
                "not signed in".into(),
                format!(r#"<a class="button" href="/login/{name}">Sign in</a>"#),
            ),
        };
        rows.push_str(&format!(
            r#"<tr><td><div class="name">{name}</div><div class="muted">{url}</div></td><td>{state}</td><td>{action}</td></tr>"#
        ));
    }
    page("loom", &format!("<table>{rows}</table>"))
}

/// When the access token stops being accepted, in the page's own words.
/// A missing time is said as missing: a login from before this column, or
/// a token endpoint that did not send `expires_in`.
fn expiry_label(expires_at: Option<i64>) -> String {
    let Some(at) = expires_at else {
        return r#"<span class="muted">expiry not reported</span>"#.into();
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if at <= now {
        return format!(
            r#"<span class="expired">expired {}</span>"#,
            html_escape(&format_unix(at))
        );
    }
    format!(
        r#"<span class="muted">expires {}</span>"#,
        html_escape(&format_unix(at))
    )
}

fn format_unix(at: i64) -> String {
    let days = at.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    let sod = at.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        sod / 3_600,
        (sod % 3_600) / 60
    )
}

pub fn done_page(name: &str, tools: i64) -> String {
    let name = html_escape(name);
    page(
        "loom",
        &format!(
            r#"<p><span class="signed-in">{name} is signed in.</span> The server listed {tools} tools, and the daemon is sending the token.</p><p><a class="button" href="/">Back</a></p>"#
        ),
    )
}

pub fn consent_page(url: &str) -> String {
    let url = html_escape(url);
    // The address is shown, not followed. A portal opens a redirect to
    // another site in a separate window, and that window's request comes
    // back without the portal's sign-in cookie, so the portal answers it
    // with its own "CSRF token mismatch" page. The person opens the
    // address themselves.
    page(
        "loom",
        &format!(
            r#"<p>Open this address to sign in. It is the server's own consent page.</p><p><a class="address" href="{url}" target="_blank" rel="noreferrer">{url}</a></p><p class="muted">Come back to this tab after allowing it.</p><script>setTimeout(()=>location.replace('/'),4000)</script>"#
        ),
    )
}

pub fn error_page(why: &str) -> String {
    page(
        "loom",
        &format!(
            r#"<p class="failed">{}</p><p><a class="button" href="/">Back</a></p>"#,
            html_escape(why)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(auth: &str, expires_at: Option<i64>) -> ServerStatus {
        ServerStatus {
            name: "linear".into(),
            url: "https://example.test/mcp".into(),
            auth: auth.into(),
            scope: None,
            tools: Some(76),
            error: None,
            signed_in_at: Some(1_700_000_000),
            expires_at,
        }
    }

    #[test]
    fn a_signed_in_server_shows_when_the_token_expires() {
        // A day ahead. A fixed date passes the expiry check once that date
        // is today, and the page then says "expired" instead of "expires".
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            + 86_400;
        let html = status_page(&[server("signed-in", Some(at))]);
        assert!(
            html.contains(&format!("expires {}", format_unix(at))),
            "{html}"
        );
        assert!(html.contains("signed in, 76 tools"), "{html}");
        assert!(!html.contains("class=\"expired\""), "{html}");
    }

    #[test]
    fn a_token_past_its_time_reads_as_expired() {
        let html = status_page(&[server("signed-in", Some(1_700_000_000))]);
        assert!(html.contains("expired 2023-11-14 22:13 UTC"), "{html}");
        assert!(!html.contains("expires 2023"), "{html}");
    }

    #[test]
    fn a_login_that_did_not_report_expiry_says_so() {
        let html = status_page(&[server("signed-in", None)]);
        assert!(html.contains("expiry not reported"), "{html}");
    }
}
