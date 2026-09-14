//! The browser view: what is registered, for the person who turned the
//! registry on.
//!
//! A registry is a thing you cannot see. Its whole job is to hold what
//! other machines say about themselves, and the only way to know it is
//! working is to look — which, until now, has meant curling the Query API
//! and reading JSON. So the registry serves one page at its own root,
//! saying what is registered and **how long each node has left**, because
//! that countdown is the difference between a node that is here and a node
//! that is merely still listed.
//!
//! It lives in the crate rather than in Bench for the same reason
//! everything else here does: the daemon that hosts this one day gets the
//! page too, without anyone porting it.
//!
//! Self-contained by construction — no scripts, no fonts, nothing fetched.
//! It refreshes itself with a `<meta>` tag, which is the whole of its
//! cleverness.

use crate::{Kind, RegisteredNode, Snapshot};

/// The whole page, ready to serve.
pub(crate) fn render(snapshot: &Snapshot) -> String {
    let mut html = String::with_capacity(4096);
    html.push_str(&format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n\
         <meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta http-equiv=\"refresh\" content=\"2\">\n\
         <title>{label}</title>\n{STYLE}</head>\n<body>\n\
         <h1>{label}</h1>\n",
        label = escape(&snapshot.label),
    ));

    let nodes = snapshot
        .counts
        .iter()
        .find(|(kind, _)| *kind == Kind::Node)
        .map(|(_, count)| *count)
        .unwrap_or_default();
    html.push_str(&format!(
        "<p class=\"lede\">{}<br>\nA node is removed {} seconds after its last heartbeat.</p>\n",
        match nodes {
            0 => "No nodes are registered.".to_string(),
            1 => "One node is registered.".to_string(),
            many => format!("{many} nodes are registered."),
        },
        snapshot.expiry_seconds,
    ));

    html.push_str("<ul class=\"counts\">\n");
    for (kind, count) in &snapshot.counts {
        html.push_str(&format!(
            "<li><b>{count}</b> {}</li>\n",
            plural_english(*kind, *count)
        ));
    }
    html.push_str("</ul>\n");

    if snapshot.nodes.is_empty() {
        html.push_str(
            "<p class=\"empty\">Nothing has registered yet.<br>\n\
             Point a node at this registry and it will appear here.</p>\n",
        );
    }
    for node in &snapshot.nodes {
        html.push_str(&node_section(node, snapshot.expiry_seconds));
    }

    html.push_str(
        "<p class=\"foot\">IS-04 v1.3 — Registration and Query (REST).<br>\n\
                   This page refreshes itself every two seconds.</p>\n</body>\n</html>\n",
    );
    html
}

fn node_section(node: &RegisteredNode, expiry: u64) -> String {
    let mut html = format!(
        "<section>\n<h2>{}</h2>\n<p class=\"about\">{}<br>\n<span class=\"id\">{}</span></p>\n",
        escape(if node.label.is_empty() {
            &node.id
        } else {
            &node.label
        }),
        if node.href.is_empty() {
            escape(&node.hostname)
        } else {
            format!("<a href=\"{href}\">{href}</a>", href = escape(&node.href))
        },
        escape(&node.id),
    );

    // The countdown, and the one thing on this page that is a warning: a
    // node past half its expiry has missed a heartbeat, and a person
    // watching should see that before it vanishes rather than after.
    let stale = node.seconds_until_removal * 2 <= expiry;
    html.push_str(&format!(
        "<p class=\"health{}\">Last heartbeat {} ago.<br>\nRemoved in {} seconds unless it \
         heartbeats.</p>\n",
        if stale { " stale" } else { "" },
        seconds(node.seconds_since_heartbeat),
        node.seconds_until_removal,
    ));

    if node.resources.is_empty() {
        html.push_str("<p class=\"empty\">It has registered nothing else.</p>\n");
    } else {
        html.push_str("<table>\n<tr><th>Type</th><th>Label</th><th>Id</th></tr>\n");
        for resource in &node.resources {
            html.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td class=\"id\">{}</td></tr>\n",
                resource.kind.singular(),
                escape(&resource.label),
                escape(&resource.id),
            ));
        }
        html.push_str("</table>\n");
    }
    html.push_str("</section>\n");
    html
}

fn seconds(count: u64) -> String {
    match count {
        0 => "less than a second".to_string(),
        1 => "1 second".to_string(),
        many => format!("{many} seconds"),
    }
}

fn plural_english(kind: Kind, count: usize) -> String {
    let singular = kind.singular();
    if count == 1 {
        singular.to_string()
    } else {
        format!("{singular}s")
    }
}

/// Everything on this page came off the network from a machine we did not
/// write, so every last field of it is escaped before it is printed.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

const STYLE: &str = "<style>\n\
  :root { color-scheme: light dark; }\n\
  body { font: 15px/1.5 -apple-system, BlinkMacSystemFont, 'Segoe UI', system-ui, sans-serif;\n\
         margin: 0 auto; max-width: 52rem; padding: 2rem 1.25rem 4rem; }\n\
  h1 { font-size: 1.4rem; margin: 0 0 .25rem; }\n\
  h2 { font-size: 1.1rem; margin: 0 0 .25rem; }\n\
  p { margin: .35rem 0; }\n\
  .lede { color: #666; }\n\
  .counts { display: flex; flex-wrap: wrap; gap: .25rem 1.25rem; list-style: none;\n\
            margin: 1rem 0 1.5rem; padding: 0; color: #666; }\n\
  section { border: 1px solid #8883; border-radius: 6px; margin: 0 0 1rem; padding: .9rem 1rem; }\n\
  .about { color: #666; }\n\
  .health { color: #666; }\n\
  .health.stale { color: #b4540a; }\n\
  .empty { color: #888; }\n\
  .id { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: .8rem; color: #888; }\n\
  table { border-collapse: collapse; margin-top: .75rem; width: 100%; }\n\
  th { text-align: left; font-weight: 600; }\n\
  th, td { border-bottom: 1px solid #8882; padding: .3rem .5rem .3rem 0; }\n\
  .foot { color: #888; margin-top: 2rem; font-size: .85rem; }\n\
</style>\n";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RegisteredResource, Snapshot};

    fn snapshot(nodes: Vec<RegisteredNode>) -> Snapshot {
        let node_count = nodes.len();
        Snapshot {
            label: "LunaLux Registry".to_string(),
            expiry_seconds: 12,
            counts: [
                (Kind::Node, node_count),
                (Kind::Device, 1),
                (Kind::Source, 0),
                (Kind::Flow, 0),
                (Kind::Sender, 2),
                (Kind::Receiver, 0),
            ],
            nodes,
        }
    }

    fn a_node() -> RegisteredNode {
        RegisteredNode {
            id: "aad9ed36-bfb9-400a-9890-a85da2e5842b".to_string(),
            label: "thirdparty-virtnode".to_string(),
            href: "http://10.0.0.9:80/".to_string(),
            hostname: "virtnode.local".to_string(),
            seconds_since_heartbeat: 1,
            seconds_until_removal: 11,
            resources: vec![RegisteredResource {
                kind: Kind::Sender,
                id: "414b3f12-fa4d-4af4-abaa-1fb2beeed59a".to_string(),
                label: "Camera 1".to_string(),
            }],
        }
    }

    #[test]
    fn an_empty_registry_says_so_rather_than_showing_nothing() {
        let page = render(&snapshot(Vec::new()));
        assert!(page.contains("No nodes are registered."), "{page}");
        assert!(page.contains("Nothing has registered yet."), "{page}");
    }

    #[test]
    fn a_registered_node_is_shown_with_what_it_registered_and_its_countdown() {
        let page = render(&snapshot(vec![a_node()]));
        assert!(page.contains("One node is registered."), "{page}");
        assert!(page.contains("thirdparty-virtnode"), "{page}");
        assert!(page.contains("http://10.0.0.9:80/"), "{page}");
        assert!(page.contains("Camera 1"), "{page}");
        assert!(page.contains("Removed in 11 seconds"), "{page}");
        assert!(
            !page.contains("class=\"health stale\""),
            "a fresh node is not flagged: {page}"
        );
    }

    /// The one warning on the page. A node halfway to removal has missed
    /// a heartbeat, and that is worth seeing before it disappears.
    #[test]
    fn a_node_that_has_missed_heartbeats_is_flagged_before_it_vanishes() {
        let mut node = a_node();
        node.seconds_since_heartbeat = 7;
        node.seconds_until_removal = 5;
        let page = render(&snapshot(vec![node]));
        assert!(page.contains("class=\"health stale\""), "{page}");
        assert!(page.contains("Last heartbeat 7 seconds ago"), "{page}");
    }

    /// Every field here was written by a machine we did not write.
    #[test]
    fn everything_a_node_said_about_itself_is_escaped() {
        let mut node = a_node();
        node.label = "<script>alert('x')</script>".to_string();
        node.href = "http://example/?a=1&b=2".to_string();
        let page = render(&snapshot(vec![node]));
        assert!(!page.contains("<script>"), "{page}");
        assert!(page.contains("&lt;script&gt;"), "{page}");
        assert!(page.contains("a=1&amp;b=2"), "{page}");
    }

    #[test]
    fn a_node_with_no_label_is_shown_by_id_rather_than_as_a_blank() {
        let mut node = a_node();
        node.label = String::new();
        let page = render(&snapshot(vec![node]));
        assert!(
            page.contains("<h2>aad9ed36-bfb9-400a-9890-a85da2e5842b</h2>"),
            "{page}"
        );
    }

    #[test]
    fn the_counts_are_written_as_english() {
        let page = render(&snapshot(vec![a_node()]));
        assert!(page.contains("<b>1</b> node"), "{page}");
        assert!(page.contains("<b>2</b> senders"), "{page}");
        assert!(page.contains("<b>0</b> sources"), "{page}");
    }
}
