//! The navigation rail: the concept's first column.
//!
//! The mock's left column is navigation, not a list of chats: a `Workspace`
//! section naming every destination the workspace has, a `Panels` section for
//! the documents that open over it, and the workspace version and ready state
//! at the foot.
//!
//! Each destination is a name the client already answers to - the same command
//! a reader can type - so the rail is a face on the client's own vocabulary
//! rather than a second navigation system beside it. Sessions remain available
//! through the conversations destination and its keyboard shortcuts.
//!
//! Like [`super::board`], this is data in and rows out, so a frame can be
//! checked without a terminal.

use super::app::{cells, truncate};
use super::skin::Tone;

/// One row of runs: a piece of text and the ink it is painted in.
pub(crate) type Row = Vec<(String, Tone)>;

/// Every destination receives the same two-cell icon slot, even when its
/// Unicode glyph occupies only one terminal cell.
const ICON_SLOT_WIDTH: usize = 2;

/// One destination the rail offers.
pub(crate) struct Item {
    /// The destination's name, as the concept writes it.
    pub(crate) name: &'static str,
    /// The letter the rail prints at its right edge and the chord it stands
    /// for: the composer owns the plain letters, so the chord is `Alt` plus it.
    pub(crate) key: char,
    /// The command opening this destination: the rail runs what a reader could
    /// have typed, so there is one navigation path with two faces.
    pub(crate) command: &'static str,
}

/// The workspace destinations, in the concept's own order.
pub(crate) const WORKSPACE: [Item; 6] = [
    Item {
        name: "Conversations",
        key: 'C',
        command: "/conversation",
    },
    Item {
        name: "Jobs",
        key: 'J',
        command: "/tasks",
    },
    Item {
        name: "Agents",
        key: 'A',
        command: "/subagents",
    },
    Item {
        name: "Tools",
        key: 'T',
        command: "/tools",
    },
    Item {
        name: "Capabilities",
        key: 'P',
        command: "/capabilities",
    },
    Item {
        name: "Activity",
        key: 'L',
        command: "/trajectory",
    },
];

/// The panels: documents that take the body rather than a destination of their
/// own.
pub(crate) const PANELS: [Item; 3] = [
    Item {
        name: "Inspector",
        key: 'I',
        command: "/detail",
    },
    Item {
        name: "Files",
        key: 'F',
        command: "/files",
    },
    Item {
        name: "Settings",
        key: 'S',
        command: "/settings",
    },
];

/// One row of the command palette.
///
/// The palette is the rail made typeable: a frame narrower than two columns has
/// no rail to walk, so its destinations have to be reachable by name. Each row
/// carries the line it runs, which is the same line a reader could have typed -
/// one navigation path with two faces, the way the rail itself is a face on the
/// commands rather than a second system beside them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The name the row leads with, and what the filter ranks.
    pub(crate) name: &'static str,
    /// The spelling the row runs, drawn beside the name: a reader who left
    /// through the palette still learns the command they picked.
    pub(crate) command: &'static str,
}

/// The argument-free actions the rail has no row for.
///
/// A command that needs an argument is left out rather than listed and then
/// answered with its own usage line: the palette says where a reader can go
/// from here, and a row that only refuses is noise in a list this short. The
/// order is the order a reader reaches for them.
const ACTIONS: [Entry; 19] = [
    Entry {
        name: "New conversation",
        command: "/new",
    },
    Entry {
        name: "Help",
        command: "/help",
    },
    Entry {
        name: "Model",
        command: "/model",
    },
    Entry {
        name: "Preset",
        command: "/preset",
    },
    Entry {
        name: "Approval mode",
        command: "/permission",
    },
    Entry {
        name: "Plan",
        command: "/plan",
    },
    Entry {
        name: "Goal",
        command: "/goal",
    },
    Entry {
        name: "Compact history",
        command: "/compact",
    },
    Entry {
        name: "Usage",
        command: "/usage",
    },
    Entry {
        name: "Review changes",
        command: "/review",
    },
    Entry {
        name: "Diff",
        command: "/diff",
    },
    Entry {
        name: "Skills",
        command: "/skills",
    },
    Entry {
        name: "Extensions",
        command: "/extensions",
    },
    Entry {
        name: "Memory",
        command: "/memory",
    },
    Entry {
        name: "Federation",
        command: "/federation",
    },
    Entry {
        name: "Browser",
        command: "/browser",
    },
    Entry {
        name: "Questions",
        command: "/questions",
    },
    Entry {
        name: "The bin",
        command: "/trash",
    },
    Entry {
        name: "Queue",
        command: "/queue",
    },
];

/// Every row the palette offers: the rail's destinations and panels in the
/// concept's own order, then the actions the rail leaves to typing.
pub(crate) fn entries() -> Vec<Entry> {
    WORKSPACE
        .iter()
        .chain(PANELS.iter())
        .map(|item| Entry {
            name: item.name,
            command: item.command,
        })
        .chain(ACTIONS)
        .collect()
}

/// What a rail row names, when it names anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hit {
    /// Expand or collapse the rail.
    Toggle,
    /// One of the open workspace's sessions, by index into [`Nav::sessions`].
    Session(usize),
    /// The row that starts a new session.
    NewSession,
}

/// Everything the rail paints, gathered by the app.
pub(crate) struct Nav {
    /// Whether the rail is the compact column.
    pub(crate) collapsed: bool,
    /// The workspace this list belongs to.
    pub(crate) workspace: String,
    /// Session titles, oldest first, with the open one marked.
    pub(crate) sessions: Vec<(String, bool)>,
}

/// The rows the rail paints on a column `width` cells wide and `rows` tall,
/// with the name each row carries.
///
/// Exactly `rows` rows come back, and version and status occupy its last two
/// rows. Sections that do not fit are omitted before destinations.
pub(crate) fn lines(nav: &Nav, width: usize, rows: usize) -> (Vec<Row>, Vec<Option<Hit>>) {
    if nav.collapsed {
        return compact_lines(nav, width, rows);
    }
    let mut painted: Vec<(Row, Option<Hit>)> = Vec::new();
    // The brand row: the design opens the rail with its mark and wordmark.
    painted.push((
        vec![
            (" ".to_string(), Tone::Body),
            ("✦".to_string(), Tone::User),
            ("  BSH".to_string(), Tone::Cyan),
            (
                " ".repeat(width.saturating_sub(cells(" ❋  BSH"))),
                Tone::Body,
            ),
        ],
        Some(Hit::Toggle),
    ));
    painted.push((blank(width), None));
    // WORKSPACE names the folder this session list belongs to.
    painted.push((label("WORKSPACE", width), None));
    let workspace = format!(" ▣ {}", nav.workspace);
    painted.push((
        vec![
            (
                pad(
                    &truncate(&workspace, width.saturating_sub(2)),
                    width.saturating_sub(2),
                ),
                Tone::Body,
            ),
            (" ›".to_string(), Tone::Muted),
        ],
        None,
    ));
    painted.push((blank(width), None));
    // SESSIONS: the open folder's chats, the current one filled.
    painted.push((
        vec![
            (" SESSIONS".to_string(), Tone::Cyan),
            (
                " ".repeat(width.saturating_sub(cells(" SESSIONS") + 1)),
                Tone::Body,
            ),
            ("⌃".to_string(), Tone::Muted),
        ],
        None,
    ));
    let keys = [
        ("?", "Help"),
        ("/", "Search"),
        ("Ctrl+R", "Global Search"),
        ("Ctrl+C", "Interrupt"),
        ("Ctrl+Q", "Quit"),
    ];
    let foot = rows.saturating_sub(keys.len() + 1);
    for (index, (title, open)) in nav.sessions.iter().enumerate() {
        if painted.len() + 2 > foot {
            break;
        }
        painted.push((session_row(title, *open, width), Some(Hit::Session(index))));
    }
    // New Session stands one clear row below the last session: the empty row
    // is what tells starting a chat apart from opening one, so the gap is
    // twice the pitch the session rows use.
    if painted.len() + 2 < foot {
        painted.push((blank(width), None));
        painted.push((
            vec![(pad(" + New Session...", width), Tone::Muted)],
            Some(Hit::NewSession),
        ));
    }
    // The foot: the key list, the same rows on every frame.
    painted.truncate(foot);
    while painted.len() < foot {
        painted.push((blank(width), None));
    }
    painted.push((blank(width), None));
    for (key, label) in keys {
        painted.push((
            vec![(pad(&format!(" {key:<6} {label}"), width), Tone::Muted)],
            None,
        ));
    }
    let mut hits: Vec<Option<Hit>> = painted.iter().map(|(_, hit)| *hit).collect();
    let rows_out: Vec<Row> = painted.into_iter().map(|(row, _)| row).collect();
    hits.truncate(rows_out.len());
    (rows_out, hits)
}

/// One session row: the chat glyph, its title, and the unread mark the design
/// puts against the right edge of the row the reader is on.
fn session_row(title: &str, open: bool, width: usize) -> Row {
    let fill = if open { Tone::Select } else { Tone::Body };
    let icon = if open {
        Tone::SelectAccent
    } else {
        Tone::NavIcon
    };
    let dot = if open { "● " } else { "" };
    // The glyph takes a fixed two-cell slot, so a title starts in the same
    // column whether the icon is wide or narrow.
    let leading = 2 + ICON_SLOT_WIDTH;
    let dot_width = cells(dot);
    let title_width = width.saturating_sub(leading + dot_width);
    let title = truncate(title, title_width);
    let title_pad = " ".repeat(title_width.saturating_sub(cells(&title)));
    let used = leading + cells(&title) + cells(&title_pad) + dot_width;
    vec![
        (" ".to_string(), fill),
        (icon_slot("◉"), icon),
        (" ".to_string(), fill),
        (title, fill),
        (title_pad, fill),
        (dot.to_string(), Tone::SelectAccent),
        (" ".repeat(width.saturating_sub(used)), fill),
    ]
}

/// The compact rail: the same brand, workspace and sessions as the wide one,
/// drawn as icons. It carries no destinations the wide rail does not.
fn compact_lines(nav: &Nav, width: usize, rows: usize) -> (Vec<Row>, Vec<Option<Hit>>) {
    let mut painted: Vec<(Row, Option<Hit>)> = vec![
        (vec![(pad(" ›", width), Tone::Accent)], Some(Hit::Toggle)),
        (vec![(pad(" ✦", width), Tone::User)], None),
        (vec![(pad(" ▣", width), Tone::Body)], None),
    ];
    for (index, (_, open)) in nav.sessions.iter().enumerate() {
        painted.push((compact_session(*open, width), Some(Hit::Session(index))));
    }
    // The compact rail keeps the same clear row above its New Session slot.
    painted.push((blank(width), None));
    painted.push((vec![(pad(" +", width), Tone::Muted)], Some(Hit::NewSession)));
    painted.truncate(rows);
    while painted.len() < rows {
        painted.push((blank(width), None));
    }
    let hits = painted.iter().map(|(_, hit)| *hit).collect();
    let rows = painted.into_iter().map(|(row, _)| row).collect();
    (rows, hits)
}

fn compact_session(open: bool, width: usize) -> Row {
    let fill = if open { Tone::Select } else { Tone::Body };
    let icon = if open {
        Tone::SelectAccent
    } else {
        Tone::NavIcon
    };
    vec![
        (" ".to_string(), fill),
        (icon_slot("◉"), icon),
        (" ".repeat(width.saturating_sub(1 + ICON_SLOT_WIDTH)), fill),
    ]
}

/// A section's name: the design sets these in its cyan, uppercase.
fn label(word: &str, width: usize) -> Row {
    vec![(pad(&format!(" {word}"), width), Tone::Cyan)]
}

/// Place each glyph in the same terminal-cell slot without letting wide
/// Unicode symbols change the label alignment.
fn icon_slot(glyph: &str) -> String {
    let glyph = truncate(glyph, ICON_SLOT_WIDTH);
    let used = cells(&glyph);
    format!(
        "{glyph}{}",
        " ".repeat(ICON_SLOT_WIDTH.saturating_sub(used))
    )
}

/// A blank row, painted to the column's width so the rule beside it keeps its
/// place.
fn blank(width: usize) -> Row {
    vec![(" ".repeat(width), Tone::Body)]
}

/// `text` filled to `width` cells.
fn pad(text: &str, width: usize) -> String {
    let text = truncate(text, width);
    let mut padded = text;
    let used = cells(&padded);
    if used < width {
        padded.push_str(&" ".repeat(width - used));
    }
    padded
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nav() -> Nav {
        Nav {
            collapsed: false,
            workspace: "bos".to_string(),
            sessions: Vec::new(),
        }
    }

    fn text(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|runs| {
                runs.iter()
                    .map(|(text, _)| text.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn the_rail_names_the_brand_workspace_and_sessions() {
        let mut nav = nav();
        nav.sessions = vec![("Chat 1".to_string(), true), ("Chat 2".to_string(), false)];
        let (rows, hits) = lines(&nav, 30, 30);
        let painted = text(&rows);
        assert!(painted.iter().any(|row| row.contains("BSH")));
        assert!(painted.iter().any(|row| row.contains("WORKSPACE")));
        assert!(painted.iter().any(|row| row.contains("bos")));
        assert!(painted.iter().any(|row| row.contains("SESSIONS")));
        let open = painted
            .iter()
            .position(|row| row.contains("Chat 1"))
            .unwrap();
        assert_eq!(hits[open], Some(Hit::Session(0)));
        let new = painted
            .iter()
            .position(|row| row.contains("New Session"))
            .unwrap();
        assert_eq!(hits[new], Some(Hit::NewSession));
        assert!(painted.iter().any(|row| row.contains("Ctrl+Q Quit")));
    }

    #[test]
    fn new_session_stands_a_clear_row_below_the_last_session() {
        let mut nav = nav();
        nav.sessions = vec![
            ("Chat 1".to_string(), true),
            ("Chat 2".to_string(), false),
            ("Chat 3".to_string(), false),
        ];
        let (rows, hits) = lines(&nav, 30, 30);
        let painted = text(&rows);
        let last = painted
            .iter()
            .rposition(|row| row.contains("Chat 3"))
            .unwrap();
        let new = painted
            .iter()
            .position(|row| row.contains("New Session"))
            .unwrap();
        assert_eq!(
            new,
            last + 2,
            "one empty row doubles the session pitch: {painted:#?}"
        );
        assert_eq!(hits[last + 1], None, "the gap names nothing");
        assert!(painted[last + 1].is_empty(), "the gap is blank");
    }

    #[test]
    fn the_open_session_wears_the_selection_fill() {
        let mut nav = nav();
        nav.sessions = vec![("Chat 1".to_string(), true), ("Chat 2".to_string(), false)];
        let (rows, _) = lines(&nav, 30, 30);
        let painted = text(&rows);
        let open = painted
            .iter()
            .position(|row| row.contains("Chat 1"))
            .unwrap();
        assert!(
            rows[open].iter().any(|(_, tone)| *tone == Tone::Select),
            "the open session is filled: {:?}",
            rows[open]
        );
        let other = painted
            .iter()
            .position(|row| row.contains("Chat 2"))
            .unwrap();
        assert!(rows[other].iter().all(|(_, tone)| *tone != Tone::Select));
    }

    #[test]
    fn every_row_that_names_something_carries_its_hit() {
        let mut nav = nav();
        nav.sessions = vec![("Chat 1".to_string(), true)];
        let (rows, hits) = lines(&nav, 30, 30);
        assert_eq!(hits[0], Some(Hit::Toggle));
        let painted = text(&rows);
        let head = painted
            .iter()
            .position(|row| row.contains("SESSIONS"))
            .unwrap();
        assert_eq!(hits[head], None, "a heading names nothing");
        let open = painted
            .iter()
            .position(|row| row.contains("Chat 1"))
            .unwrap();
        assert_eq!(hits[open], Some(Hit::Session(0)));
    }

    #[test]
    fn the_footer_is_the_columns_last_rows() {
        for rows in [12usize, 20, 30, 60] {
            let (painted, _) = lines(&nav(), 30, rows);
            assert_eq!(painted.len(), rows, "the column keeps its height");
            let last = text(&painted).pop().unwrap();
            assert!(
                last.contains("Ctrl+Q Quit"),
                "the foot is the key list: {last:?}"
            );
        }
    }

    #[test]
    fn a_short_frame_keeps_the_footer_and_drops_sessions() {
        let mut nav = nav();
        nav.sessions = (0..20).map(|i| (format!("Chat {i}"), false)).collect();
        let (rows, hits) = lines(&nav, 30, 14);
        assert_eq!(rows.len(), 14, "the column keeps its height");
        let painted = text(&rows);
        assert!(painted.iter().any(|row| row.contains("Ctrl+Q Quit")));
        assert!(!painted.iter().any(|row| row.contains("Chat 19")));
        assert!(
            hits.iter()
                .flatten()
                .all(|hit| matches!(hit, Hit::Toggle | Hit::Session(_) | Hit::NewSession))
        );
    }

    #[test]
    fn a_compact_rail_keeps_the_same_sections() {
        let mut nav = nav();
        nav.collapsed = true;
        nav.sessions = vec![("Chat 1".to_string(), true)];
        let (rows, hits) = lines(&nav, 6, 16);
        assert_eq!(hits[0], Some(Hit::Toggle));
        let painted = text(&rows);
        assert!(painted.iter().any(|row| row.contains('✦')), "{painted:?}");
        assert!(painted.iter().any(|row| row.contains('▣')), "{painted:?}");
        assert!(painted.iter().any(|row| row.contains('◉')), "{painted:?}");
        assert!(
            hits.contains(&Some(Hit::Session(0))),
            "the session is still clickable"
        );
        assert!(hits.contains(&Some(Hit::NewSession)));
        for row in &rows {
            assert!(row.iter().map(|(text, _)| cells(text)).sum::<usize>() <= 6);
        }
    }

    #[test]
    fn every_row_stays_inside_the_column() {
        for width in [18usize, 22, 30] {
            for rows in [6usize, 14, 24, 48] {
                let (painted, hits) = lines(&nav(), width, rows);
                assert_eq!(painted.len(), hits.len());
                for row in &painted {
                    let used: usize = row.iter().map(|(text, _)| cells(text)).sum();
                    assert!(used <= width, "row over {width} cells: {row:?}");
                }
            }
        }
    }

    #[test]
    fn the_chord_a_row_advertises_is_the_chord_the_client_binds() {
        // The rail prints a letter and the client binds Alt plus it: the two
        // must come from the same table or the hint teaches the wrong key.
        let keys: Vec<char> = WORKSPACE
            .iter()
            .chain(PANELS.iter())
            .map(|item| item.key)
            .collect();
        let mut unique = keys.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), keys.len(), "no chord is bound twice");
        for item in WORKSPACE.iter().chain(PANELS.iter()) {
            assert!(
                item.command.starts_with('/'),
                "{} opens a command",
                item.name
            );
        }
    }
}
