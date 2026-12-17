//! Webview RPC: `MainThreadWebviews`, `MainThreadWebviewPanels` and
//! `MainThreadWebviewViews`.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::rpc::{Arg, Reply};
use super::{
    PROXY_MAIN_THREAD_WEBVIEW_PANELS, PROXY_MAIN_THREAD_WEBVIEW_VIEWS, PROXY_MAIN_THREAD_WEBVIEWS,
    Session,
};

impl Session {
    /// Answer one webview request, or `None` when the method belongs elsewhere.
    pub(super) fn handle_webview_rpc(
        &mut self,
        rpc_id: u8,
        method: &str,
        args: &[Arg],
    ) -> Option<Result<Reply, Value>> {
        let json_arg = |index: usize| match args.get(index) {
            Some(Arg::Json(value)) => value.clone(),
            _ => Value::Null,
        };
        let text_arg = |index: usize| match args.get(index) {
            Some(Arg::Json(Value::String(value))) => value.clone(),
            Some(Arg::Json(value)) => value.to_string(),
            _ => String::new(),
        };
        match (rpc_id, method) {
            (PROXY_MAIN_THREAD_WEBVIEWS, "$setHtml") => {
                let handle = text_arg(0);
                let html = text_arg(1);
                self.webviews.set_html(&handle, &html);
                Some(Ok(Reply::Empty))
            }
            (PROXY_MAIN_THREAD_WEBVIEWS, "$setOptions") => {
                let handle = text_arg(0);
                let options = json_arg(1);
                self.webviews.set_options(&handle, &options);
                Some(Ok(Reply::Empty))
            }
            (PROXY_MAIN_THREAD_WEBVIEWS, "$postMessage") => {
                let handle = text_arg(0);
                let message = text_arg(1);
                let buffers: Vec<Vec<u8>> = args
                    .iter()
                    .skip(2)
                    .filter_map(|arg| match arg {
                        Arg::Buffer(bytes) => Some(bytes.clone()),
                        _ => None,
                    })
                    .collect();
                let delivered = self.webviews.post_message(&handle, &message, buffers);
                Some(Ok(Reply::Json(json!(delivered))))
            }
            (PROXY_MAIN_THREAD_WEBVIEW_PANELS, "$createWebviewPanel") => {
                let handle = text_arg(1);
                let view_type = text_arg(2);
                let options = json_arg(3);
                let title = options
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let webview_options = options
                    .get("webviewOptions")
                    .cloned()
                    .unwrap_or(Value::Null);
                if let Err(error) =
                    self.webviews
                        .register_panel(&handle, &view_type, &title, &webview_options)
                {
                    return Some(Err(Value::String(error)));
                }
                Some(Ok(Reply::Empty))
            }
            (PROXY_MAIN_THREAD_WEBVIEW_PANELS, "$disposeWebview") => {
                let handle = text_arg(0);
                self.webviews.dispose(&handle);
                Some(Ok(Reply::Empty))
            }
            (PROXY_MAIN_THREAD_WEBVIEW_PANELS, "$setTitle") => {
                let handle = text_arg(0);
                let title = text_arg(1);
                self.webviews.set_title(&handle, &title);
                Some(Ok(Reply::Empty))
            }
            (PROXY_MAIN_THREAD_WEBVIEW_PANELS, "$setIconPath") => Some(Ok(Reply::Empty)),
            (PROXY_MAIN_THREAD_WEBVIEW_PANELS, "$reveal") => Some(Ok(Reply::Empty)),
            (PROXY_MAIN_THREAD_WEBVIEW_VIEWS, "$registerWebviewViewProvider") => {
                let view_type = text_arg(1);
                self.webviews.register_view(&view_type);
                Some(Ok(Reply::Empty))
            }
            (PROXY_MAIN_THREAD_WEBVIEW_VIEWS, "$unregisterWebviewViewProvider") => {
                let view_type = text_arg(0);
                self.webviews.unregister_view(&view_type);
                Some(Ok(Reply::Empty))
            }
            (PROXY_MAIN_THREAD_WEBVIEW_VIEWS, "$setWebviewViewTitle") => {
                let handle = text_arg(0);
                let title = text_arg(1);
                self.webviews.set_title(&handle, &title);
                Some(Ok(Reply::Empty))
            }
            (PROXY_MAIN_THREAD_WEBVIEW_VIEWS, "$setWebviewViewDescription") => {
                Some(Ok(Reply::Empty))
            }
            (PROXY_MAIN_THREAD_WEBVIEW_VIEWS, "$setWebviewViewBadge") => Some(Ok(Reply::Empty)),
            (PROXY_MAIN_THREAD_WEBVIEW_VIEWS, "$show") => Some(Ok(Reply::Empty)),
            _ => None,
        }
    }
}

/// The `webview/context` menu a package contributes, resolved for one page.
///
/// The workbench builds this menu from `contributes.menus["webview/context"]`:
/// an entry shows when its `when` clause holds for the context keys the
/// extension set (`setContext`) plus the page's `data-vscode-context`, which
/// wins where the two name the same key; its label is the command's title; and
/// its `group` (`1_shipping@6` is group `1_shipping`, order 6) places it in a
/// block, with a separator where blocks meet. Unless the page asks for
/// `preventDefaultContextMenuItems`, the clipboard items close the menu as
/// they do in the workbench.
pub(super) fn context_menu(
    description: &Value,
    view_type: &str,
    keys: &Value,
    data: &Value,
) -> Vec<Value> {
    let titles = command_titles(description);
    let mut merged = keys.as_object().cloned().unwrap_or_default();
    for (key, value) in data.as_object().into_iter().flatten() {
        merged.insert(key.clone(), value.clone());
    }
    merged
        .entry("webviewId".to_string())
        .or_insert_with(|| json!(view_type));
    let keys = Value::Object(merged);
    // The command a menu item runs is handed the page's own context, which is
    // where an extension's handler reads the record it was clicked on.
    let mut argument = data.as_object().cloned().unwrap_or_default();
    argument
        .entry("webviewId".to_string())
        .or_insert_with(|| json!(view_type));
    let argument = Value::Object(argument);

    let mut entries: Vec<MenuEntry> = Vec::new();
    let contributes = description
        .get("contributes")
        .and_then(|contributes| contributes.get("menus"))
        .and_then(|menus| menus.get("webview/context"))
        .and_then(Value::as_array);
    for (index, entry) in contributes.into_iter().flatten().enumerate() {
        let Some(command) = entry.get("command").and_then(Value::as_str) else {
            continue;
        };
        let when = entry
            .get("when")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !super::when::matches(when, &keys) {
            continue;
        }
        let Some(label) = titles.get(command) else {
            continue;
        };
        let (group, order) = group_of(entry.get("group").and_then(Value::as_str));
        entries.push(MenuEntry {
            group,
            order,
            index,
            item: json!({
                "label": label,
                "command": command,
                "args": [argument.clone()],
            }),
        });
    }
    if !keys["preventDefaultContextMenuItems"]
        .as_bool()
        .unwrap_or(false)
    {
        let first = entries.len();
        for (offset, (action, label)) in [("cut", "Cut"), ("copy", "Copy"), ("paste", "Paste")]
            .into_iter()
            .enumerate()
        {
            entries.push(MenuEntry {
                group: "5_cutcopypaste".to_string(),
                order: offset as f64 + 1.0,
                index: first + offset,
                item: json!({ "label": label, "action": action }),
            });
        }
    }
    entries.sort_by(|left, right| {
        group_rank(&left.group)
            .cmp(&group_rank(&right.group))
            .then(left.order.total_cmp(&right.order))
            .then(left.index.cmp(&right.index))
    });
    let mut items: Vec<Value> = Vec::new();
    let mut current: Option<&str> = None;
    for entry in &entries {
        if current.is_some_and(|group| group != entry.group) {
            items.push(json!({ "separator": true }));
        }
        current = Some(&entry.group);
        items.push(entry.item.clone());
    }
    items
}

struct MenuEntry {
    group: String,
    order: f64,
    index: usize,
    item: Value,
}

/// A contributed command's title, the label its menu entry shows.
fn command_titles(description: &Value) -> BTreeMap<&str, &str> {
    description
        .get("contributes")
        .and_then(|contributes| contributes.get("commands"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|command| {
            Some((
                command.get("command")?.as_str()?,
                command.get("title")?.as_str()?,
            ))
        })
        .collect()
}

/// Split a `group@order` contribution into its group and its order.
fn group_of(group: Option<&str>) -> (String, f64) {
    let group = group.unwrap_or_default();
    match group.split_once('@') {
        Some((name, order)) => (name.to_string(), order.parse::<f64>().unwrap_or_default()),
        None => (group.to_string(), 0.0),
    }
}

/// Where one group sorts: `navigation` first, then the numbered groups in
/// their numeric order, so `10_later` follows `9_earlier`.
fn group_rank(group: &str) -> (u8, u64, &str) {
    if group == "navigation" {
        return (0, 0, "");
    }
    let (prefix, name) = match group.split_once('_') {
        Some((prefix, name)) => (prefix, name),
        None => (group, ""),
    };
    match prefix.parse::<u64>() {
        Ok(order) => (1, order, name),
        Err(_) => (1, u64::MAX, group),
    }
}

#[cfg(test)]
mod tests {
    use super::context_menu;
    use serde_json::{Value, json};

    /// The shape VisualJJ's `contributes` takes for the ISL view's commit menu.
    fn visualjj() -> Value {
        json!({
            "contributes": {
                "commands": [
                    { "command": "visualjj.commit.go-to-commit", "title": "Go to Commit" },
                    { "command": "visualjj.commit.create-pr", "title": "Create PR" },
                    { "command": "visualjj.commit.ship-now", "title": "Ship Now" },
                    { "command": "visualjj.commit.new-thread-here", "title": "New Thread Here" }
                ],
                "menus": {
                    "webview/context": [
                        {
                            "command": "visualjj.commit.create-pr",
                            "when": "webviewId == 'visualjj.isl' && element == 'commit' && canCreateRequest && !altKeyPressed",
                            "group": "1_shipping@1"
                        },
                        {
                            "command": "visualjj.commit.ship-now",
                            "when": "webviewId == 'visualjj.isl' && element == 'commit' && canShipNow",
                            "group": "1_shipping@6"
                        },
                        {
                            "command": "visualjj.commit.go-to-commit",
                            "when": "webviewId == 'visualjj.isl' && element == 'commit' && canGoTo",
                            "group": "0_goto@1"
                        },
                        {
                            "command": "visualjj.commit.new-thread-here",
                            "when": "webviewId == 'visualjj.isl' && element == 'commit' && canNewThread",
                            "group": "7_other@3"
                        }
                    ]
                }
            }
        })
    }

    fn labels(items: &[Value]) -> Vec<String> {
        items
            .iter()
            .map(|item| match item["label"].as_str() {
                Some(label) => label.to_string(),
                None => "-".to_string(),
            })
            .collect()
    }

    #[test]
    fn a_commit_menu_holds_the_items_the_page_context_enables_in_group_order() {
        let items = context_menu(
            &visualjj(),
            "visualjj.isl",
            &json!({}),
            &json!({
                "element": "commit",
                "change_id": "wqnwkozp",
                "commit_id": "1e2f3a4b",
                "canCreateRequest": true,
                "canShipNow": true,
                "canGoTo": false,
                "canNewThread": true,
                "altKeyPressed": false,
                "preventDefaultContextMenuItems": true,
            }),
        );
        assert_eq!(
            labels(&items),
            ["Create PR", "Ship Now", "-", "New Thread Here"]
        );
        assert_eq!(items[0]["command"], "visualjj.commit.create-pr");
        // The command receives the page's context, which is where VisualJJ's
        // handlers read `change_id` and `commit_id` from.
        assert_eq!(items[0]["args"][0]["change_id"], "wqnwkozp");
        assert_eq!(items[0]["args"][0]["commit_id"], "1e2f3a4b");
        assert_eq!(items[0]["args"][0]["webviewId"], "visualjj.isl");
        assert_eq!(items[3]["command"], "visualjj.commit.new-thread-here");
    }

    #[test]
    fn another_view_and_another_element_show_none_of_these_items() {
        let context = json!({
            "element": "commit",
            "canCreateRequest": true,
            "preventDefaultContextMenuItems": true,
        });
        assert!(context_menu(&visualjj(), "visualjj.agent-view", &json!({}), &context).is_empty());
        let other = json!({
            "element": "file",
            "canCreateRequest": true,
            "preventDefaultContextMenuItems": true,
        });
        assert!(context_menu(&visualjj(), "visualjj.isl", &json!({}), &other).is_empty());
    }

    #[test]
    fn the_clipboard_items_close_a_menu_that_did_not_ask_to_hide_them() {
        let items = context_menu(
            &visualjj(),
            "visualjj.isl",
            &json!({}),
            &json!({ "element": "commit", "canGoTo": true }),
        );
        assert_eq!(
            labels(&items),
            ["Go to Commit", "-", "Cut", "Copy", "Paste"]
        );
        assert_eq!(items[2]["action"], "cut");
        assert_eq!(items[4]["action"], "paste");
    }

    #[test]
    fn a_key_the_extension_set_gates_a_menu_and_page_data_wins_where_both_name_it() {
        let description = json!({
            "contributes": {
                "commands": [{ "command": "ext.copy", "title": "Copy Signatures" }],
                "menus": {
                    "webview/context": [{
                        "command": "ext.copy",
                        "when": "signatures.count > 0 && !signatures.busy",
                        "group": "navigation"
                    }]
                }
            }
        });
        let items = context_menu(
            &description,
            "ext.view",
            &json!({ "preventDefaultContextMenuItems": true, "signatures": { "count": 2, "busy": false } }),
            &json!({ "signatures": { "busy": true } }),
        );
        assert!(items.is_empty(), "the page says the signatures are busy");
        let items = context_menu(
            &description,
            "ext.view",
            &json!({ "preventDefaultContextMenuItems": true, "signatures": { "count": 2, "busy": false } }),
            &json!({}),
        );
        assert_eq!(labels(&items), ["Copy Signatures"]);
    }
}
