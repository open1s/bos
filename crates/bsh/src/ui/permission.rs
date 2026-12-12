//! The permission MODE: the reader's one access decision.

use crate::caps::WorkspaceEgress;
use crate::i18n::{Lang, tr, tr_args};
use crate::settings::Effective;
use crate::settings::resolve::{PermissionResolution, SandboxResolution};
use crate::state::AppState;

/// The three modes, in the reference's own order.
pub(crate) const MODES: [Mode; 3] = [Mode::ReadOnly, Mode::WorkspaceWrite, Mode::FullAccess];

/// One permission mode, mapped onto the tier the build obeys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Nothing is written and no command runs.
    ReadOnly,
    /// Writes and commands are confined to the workspace.
    WorkspaceWrite,
    /// No confinement: files anywhere can be written, and the shell's own
    /// network bypasses the sandbox allowlist.
    FullAccess,
}

impl Mode {
    /// The stored tier value, exactly the one `Settings.permission` holds.
    pub(crate) fn value(self) -> &'static str {
        match self {
            Self::ReadOnly => crate::caps::READ_ONLY,
            Self::WorkspaceWrite => crate::caps::WORKSPACE_WRITE,
            Self::FullAccess => crate::caps::FULL_ACCESS,
        }
    }

    /// The mode a stored permission value names. Unknown text is read-only,
    /// matching `PermissionResolution`'s fail-closed normalisation.
    pub(crate) fn from_permission(value: &str) -> Self {
        match value.trim() {
            crate::caps::WORKSPACE_WRITE => Self::WorkspaceWrite,
            crate::caps::FULL_ACCESS => Self::FullAccess,
            _ => Self::ReadOnly,
        }
    }

    /// Rank for "lesser-or-equal" comparisons: read-only < workspace < full.
    pub(crate) fn rank(self) -> u8 {
        match self {
            Self::ReadOnly => 0,
            Self::WorkspaceWrite => 1,
            Self::FullAccess => 2,
        }
    }

    /// The reference's own label key.
    pub(crate) fn label_key(self) -> &'static str {
        match self {
            Self::ReadOnly => "permission.presetReadOnly",
            Self::WorkspaceWrite => "permission.presetWorkspaceWrite",
            Self::FullAccess => "permission.presetFullAccess",
        }
    }

    /// The one-line consequence key, in the reader's words.
    pub(crate) fn consequence_key(self) -> &'static str {
        match self {
            Self::ReadOnly => "permission.consequenceReadOnly",
            Self::WorkspaceWrite => "permission.consequenceWorkspace",
            Self::FullAccess => "permission.consequenceFull",
        }
    }

    /// The locale key of the SHORT qualifier a menu row carries.
    pub(crate) fn qualifier_key(self) -> &'static str {
        match self {
            Self::ReadOnly => "permission.consequenceReadOnly",
            Self::WorkspaceWrite => "permission.shortWorkspace",
            Self::FullAccess => "permission.shortFull",
        }
    }

    /// The label in the active language.
    pub(crate) fn label(self, lang: Lang) -> String {
        tr(lang, self.label_key())
    }

    /// The short qualifier in the active language.
    pub(crate) fn qualifier(self, lang: Lang) -> String {
        tr(lang, self.qualifier_key())
    }

    /// The DETAILED consequence in the active language, network included.
    pub(crate) fn consequence(
        self,
        lang: Lang,
        preset_forces_heel: bool,
        release: ShellRelease,
        network: &NetworkFacts<'_>,
    ) -> String {
        let released = release != ShellRelease::None;
        let (head, clause) = match self {
            // No shell exists at this mode, so a release changes nothing and
            // the sentence keeps stating the session tier's own egress refusal.
            Self::ReadOnly => (self.consequence_key(), tr(lang, "permission.netReadOnly")),
            Self::WorkspaceWrite if released => (
                "permission.consequenceWorkspaceSandboxOff",
                tr(lang, "permission.netCommandsUnconfined"),
            ),
            // A full-access shell that a preset keeps confined names the reach
            // the shell and the tools share.
            Self::FullAccess if preset_forces_heel => (
                "permission.consequenceFullShell",
                network_sentence(network.reach(), None, lang),
            ),
            // An unconfined full-access shell: "bypasses the allowlist" was the
            // old copy, but with no proxy the allowlist was never consulted.
            Self::FullAccess if released => (
                "permission.consequenceFullSandboxOff",
                tr(lang, "permission.netCommandsUnconfined"),
            ),
            Self::FullAccess => (
                self.consequence_key(),
                network_sentence(
                    network.reach(),
                    Some(tr(lang, "permission.netActorsTools")),
                    lang,
                ),
            ),
            Self::WorkspaceWrite => (
                self.consequence_key(),
                network_sentence(
                    network.reach(),
                    Some(tr(lang, "permission.netActorsCommands")),
                    lang,
                ),
            ),
        };
        // English joins two sentences with a space; Chinese punctuation carries
        // its own spacing, so the full stops must touch.
        let separator = if lang == Lang::En { " " } else { "" };
        format!("{}{separator}{clause}", tr(lang, head))
    }
}

/// Whether the settings master switch released the shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShellRelease {
    /// Confinement is not released by a policy.
    None,
    /// The settings master switch turned heel off.
    Settings,
}

/// The network reach the DETAILED sentence must state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NetworkReach {
    /// No workspace file and no preset narrowing: nothing constrains egress.
    Unrestricted,
    /// The workspace file declares rules; the preset adds none.
    WorkspaceAllowlist,
    /// The preset declares rules, intersected with the workspace's own.
    PresetAllowlist,
    /// The file exists and declares no rule: a deliberate deny-all.
    DeniedByWorkspace,
    /// The preset declares `egress = []`: a deliberate deny-all.
    DeniedByPreset,
}

impl NetworkReach {
    /// Whether any destination can be reached.
    #[cfg(test)]
    pub(crate) fn permitted(self) -> bool {
        !matches!(self, Self::DeniedByWorkspace | Self::DeniedByPreset)
    }

    /// The phrase stating this reach ("network available, ..." / "network denied
    /// by ..."), from the policy's own vocabulary.
    fn phrase_key(self) -> &'static str {
        match self {
            Self::Unrestricted => "permission.netReachFree",
            Self::WorkspaceAllowlist => "permission.netReachWorkspace",
            Self::PresetAllowlist => "permission.netReachPreset",
            Self::DeniedByWorkspace => "permission.netDenyWorkspace",
            Self::DeniedByPreset => "permission.netDenyPreset",
        }
    }
}

/// The two facts a mode's network clause is derived from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NetworkFacts<'a> {
    /// The workspace `.bsh/egress-allowlist` file's tri-state.
    pub(crate) workspace: WorkspaceEgress,
    /// The resolved preset's own `egress`: none inherits the workspace, an empty
    /// list denies every destination, entries narrow the workspace's reach.
    pub(crate) preset: Option<&'a [String]>,
}

impl<'a> NetworkFacts<'a> {
    /// The workspace floor alone.
    pub(crate) fn for_workspace(state: &'a AppState) -> Self {
        Self {
            workspace: workspace_egress(state.egress_allowlist_present, &state.egress_allowlist),
            preset: None,
        }
    }

    /// The reach after the preset intersects the workspace's.
    pub(crate) fn reach(&self) -> NetworkReach {
        match self.preset {
            Some([]) => NetworkReach::DeniedByPreset,
            Some(_) => match self.workspace {
                WorkspaceEgress::Absent | WorkspaceEgress::Rules(_) => {
                    NetworkReach::PresetAllowlist
                }
                WorkspaceEgress::Empty => NetworkReach::DeniedByWorkspace,
            },
            None => match self.workspace {
                WorkspaceEgress::Absent => NetworkReach::Unrestricted,
                WorkspaceEgress::Rules(_) => NetworkReach::WorkspaceAllowlist,
                WorkspaceEgress::Empty => NetworkReach::DeniedByWorkspace,
            },
        }
    }
}

/// The workspace file's state, from the two facts the app already read.
pub(crate) fn workspace_egress(present: bool, entries: &[String]) -> WorkspaceEgress {
    if !present {
        return WorkspaceEgress::Absent;
    }
    let rules = agent::policy::EgressRuleSet::parse(entries);
    if rules.is_empty() {
        WorkspaceEgress::Empty
    } else {
        WorkspaceEgress::Rules(rules)
    }
}

/// One sentence stating the network reach, in `reach`'s terms.
fn network_sentence(reach: NetworkReach, actors: Option<String>, lang: Lang) -> String {
    let phrase = tr(lang, reach.phrase_key());
    match actors {
        Some(actors) => tr_args(
            lang,
            "permission.netActors",
            &[("actors", actors), ("reach", phrase)],
        ),
        None => capitalise(&tr_args(
            lang,
            "permission.netGeneric",
            &[("reach", phrase)],
        )),
    }
}

/// Upper-case the first character of a sentence fragment.
fn capitalise(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// The three rows the permission chip draws for one resolved session.
pub(crate) fn permission_rows(lang: Lang, effective: &Effective) -> Vec<ModeChoice> {
    rows(lang, &effective.permission).to_vec()
}

/// One row of the mode menu: what it says, whether it is the current mode, and
/// whether the preset in force allows it.
#[derive(Clone, Debug)]
pub(crate) struct ModeChoice {
    /// The mode the row selects.
    pub(crate) mode: Mode,
    /// The row's single line: the label and a qualifier short enough that the
    /// three modes can be compared at a glance, or why a preset keeps the
    /// session lower. The detailed sentence is NOT here; see
    /// [`Mode::qualifier`] and [`Mode::consequence`].
    pub(crate) text: String,
    /// Whether this row is the mode in force.
    pub(crate) checked: bool,
    /// Whether picking it can take effect. A preset that caps the session
    /// disables the modes above its ceiling, so a press cannot record a mode
    /// the preset silently overrides.
    pub(crate) enabled: bool,
}

/// The three menu rows: label plus SHORT qualifier, current mode marked.
pub(crate) fn rows(lang: Lang, permission: &PermissionResolution) -> [ModeChoice; 3] {
    let effective = Mode::from_permission(&permission.effective);
    // A mode above the effective one is only unavailable when a PRESET lowered
    // it. Without a ceiling, Full access is a real choice from Workspace Write.
    let capped = permission.reduced_by.is_some();
    MODES.map(|mode| {
        let enabled = !capped || mode.rank() <= effective.rank();
        let qualifier = if enabled {
            mode.qualifier(lang)
        } else {
            tr_args(
                lang,
                "permission.keptShort",
                &[("mode", effective.label(lang))],
            )
        };
        ModeChoice {
            mode,
            text: format!("{} · {qualifier}", mode.label(lang)),
            checked: mode == effective,
            enabled,
        }
    })
}

/// The chip's own text: the mode in force, in plain words.
pub(crate) fn chip_text(lang: Lang, permission: &PermissionResolution) -> String {
    Mode::from_permission(&permission.effective).label(lang)
}

/// The preset card's mode line: the grade name and one plain sentence about
/// what the resolved mode permits.
pub(crate) fn card_mode_line(
    lang: Lang,
    grade: &str,
    permission: &PermissionResolution,
    sandbox: &SandboxResolution,
) -> String {
    let effective = Mode::from_permission(&permission.effective);
    let sentence = if permission.reduced_by.is_some() {
        if sandbox.switch_off {
            if effective == Mode::ReadOnly {
                tr_args(
                    lang,
                    "permission.cardCappedSandboxOffNoShell",
                    &[("mode", effective.label(lang))],
                )
            } else {
                tr_args(
                    lang,
                    "permission.cardCappedSandboxOff",
                    &[("mode", effective.label(lang))],
                )
            }
        } else {
            tr_args(
                lang,
                "permission.cardCapped",
                &[("mode", effective.label(lang))],
            )
        }
    } else if sandbox.switch_off {
        match effective {
            Mode::ReadOnly => tr(lang, "permission.cardReadOnlySandboxOff"),
            Mode::WorkspaceWrite => tr(lang, "permission.cardWorkspaceSandboxOff"),
            Mode::FullAccess if sandbox.off_by_preset => tr(lang, "permission.cardFullPresetOff"),
            Mode::FullAccess if sandbox.off_by_settings => {
                tr(lang, "permission.cardFullSettingsOff")
            }
            Mode::FullAccess => tr(lang, "permission.cardFullReleased"),
        }
    } else if effective == Mode::FullAccess && sandbox.heel {
        tr(lang, "permission.cardFullShell")
    } else {
        tr(
            lang,
            match effective {
                Mode::ReadOnly => "permission.cardReadOnly",
                Mode::WorkspaceWrite => "permission.cardWorkspace",
                Mode::FullAccess => "permission.cardFull",
            },
        )
    };
    format!("{grade} · {sentence}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolution(requested: &str, ceiling: Option<&str>) -> PermissionResolution {
        PermissionResolution::resolve(requested, ceiling)
    }

    /// One rule list owned for the duration of a case.
    fn entries(list: &[&str]) -> Vec<String> {
        list.iter().map(|entry| entry.to_string()).collect()
    }

    /// The network facts for one workspace-file state and one preset field.
    fn facts<'a>(
        present: bool,
        entries: &'a [String],
        preset: Option<&'a [String]>,
    ) -> NetworkFacts<'a> {
        NetworkFacts {
            workspace: workspace_egress(present, entries),
            preset,
        }
    }

    /// An ABSENT file, with no preset narrowing: the unrestricted state.
    fn absent<'a>(none: &'a [String]) -> NetworkFacts<'a> {
        facts(false, none, None)
    }

    /// The three modes map onto the three tiers, and nothing else exists.
    #[test]
    fn the_three_modes_are_the_three_tiers() {
        assert_eq!(
            MODES.map(Mode::value),
            [
                crate::caps::READ_ONLY,
                crate::caps::WORKSPACE_WRITE,
                crate::caps::FULL_ACCESS,
            ]
        );
        let none: Vec<String> = Vec::new();
        let open = absent(&none);
        for mode in MODES {
            assert_eq!(Mode::from_permission(mode.value()), mode);
            assert_ne!(mode.label(Lang::En), mode.label_key());
            assert_ne!(
                mode.consequence(Lang::En, false, ShellRelease::None, &open),
                mode.consequence_key()
            );
            assert_ne!(mode.label(Lang::Zh), mode.label_key());
            assert_ne!(
                mode.consequence(Lang::Zh, false, ShellRelease::None, &open),
                mode.consequence_key()
            );
        }
        assert_eq!(
            Mode::from_permission("not-a-mode"),
            Mode::ReadOnly,
            "unknown text fails closed to the tier the resolution normalises to"
        );
    }

    /// The labels are the reference's own, measured from
    /// `dsh-client-ui-permission-presets`: Read Only / Workspace Write /
    /// Full access, 仅可查看 / 工作区内修改 / 完全权限. The consequence line is
    /// bsh's own plain-language addition; the NAME is never invented.
    #[test]
    fn the_mode_labels_are_the_reference_wording() {
        let en = MODES.map(|mode| mode.label(Lang::En));
        assert_eq!(en, ["Read Only", "Workspace Write", "Full access"]);
        let zh = MODES.map(|mode| mode.label(Lang::Zh));
        assert_eq!(zh, ["仅可查看", "工作区内修改", "完全权限"]);
        let none: Vec<String> = Vec::new();
        let open = absent(&none);
        for mode in MODES {
            assert!(
                !mode
                    .consequence(Lang::En, false, ShellRelease::None, &open)
                    .is_empty()
            );
            assert!(
                !mode
                    .consequence(Lang::Zh, false, ShellRelease::None, &open)
                    .is_empty()
            );
        }
    }

    /// The workspace file is classified in the three states the policy reads,
    /// through the policy's own parser: absent is nothing, present-with-no-rule
    /// is the deny-all floor, and present-with-rules is the allowlist.
    #[test]
    fn the_workspace_file_is_classified_in_three_states() {
        let none: Vec<String> = Vec::new();
        let comments = entries(&["# a comment only", ""]);
        let rules = entries(&["203.0.113.7"]);
        assert_eq!(workspace_egress(false, &none), WorkspaceEgress::Absent);
        assert_eq!(
            workspace_egress(true, &none),
            WorkspaceEgress::Empty,
            "a file that declares no rule is the deliberate deny-all"
        );
        assert_eq!(
            workspace_egress(true, &comments),
            WorkspaceEgress::Empty,
            "comments are not rules: the file still denies every destination"
        );
        assert!(matches!(
            workspace_egress(true, &rules),
            WorkspaceEgress::Rules(_)
        ));
    }

    /// EVERY WRITABLE detailed sentence states the network, in both locales, and
    /// its clause is the resolved state: an absent file is unrestricted, a
    /// present file with no rule denies all, and a present file with rules is
    /// the workspace allowlist. A hardcoded "allowlist" passes one case and lies
    /// in the other two, which is what this discriminates against.
    #[test]
    fn the_detailed_sentence_states_the_network_truth_for_the_three_file_states() {
        let none: Vec<String> = Vec::new();
        let rules = entries(&["203.0.113.7"]);
        // present, entries, EN fragment, ZH fragment, is the reach permitted.
        let cases: [(bool, &[String], &str, &str, bool); 3] = [
            (
                false,
                &none,
                "network available, unrestricted",
                "网络可用，不受限",
                true,
            ),
            (
                true,
                &none,
                "network denied by the workspace allowlist",
                "网络被工作区白名单拒绝",
                false,
            ),
            (
                true,
                &rules,
                "network available, bounded by the workspace allowlist",
                "网络可用，受工作区白名单约束",
                true,
            ),
        ];
        for mode in [Mode::WorkspaceWrite, Mode::FullAccess] {
            for lang in [Lang::En, Lang::Zh] {
                // The word for an unrestricted network: a deny-all state may
                // not use it, which is what the negative half discriminates.
                let (word, free, denied) = match lang {
                    Lang::En => ("network", "unrestricted", "network denied"),
                    Lang::Zh => ("网络", "不受限", "网络被"),
                };
                for (present, list, en, zh, permitted) in cases {
                    let facts = facts(present, list, None);
                    let line = mode.consequence(lang, false, ShellRelease::None, &facts);
                    let expected = if lang == Lang::En { en } else { zh };
                    assert!(
                        line.contains(word),
                        "{mode:?} in {lang:?} says nothing about the network: {line}"
                    );
                    assert!(
                        line.contains(expected),
                        "{mode:?} in {lang:?} must say {expected:?}: {line}"
                    );
                    assert_eq!(
                        facts.reach().permitted(),
                        permitted,
                        "{mode:?} resolved the wrong reach"
                    );
                    if permitted {
                        assert!(
                            !line.contains(denied),
                            "{mode:?} in {lang:?} claims a denial the state does not have: {line}"
                        );
                    } else {
                        assert!(
                            !line.contains(free),
                            "{mode:?} in {lang:?} claims an open network a deny-all file forbids: {line}"
                        );
                    }
                }
            }
        }
    }

    /// NEGATIVE: a WRITABLE detailed sentence governed by a deny-all preset
    /// neither reads as an open network nor hides the preset behind the
    /// workspace file. Both workspace states are exercised, because the preset
    /// wins either way. Read Only is exempt because it never states a derived
    /// reach: its sentence refuses the local network itself, which is pinned
    /// separately.
    #[test]
    fn a_deny_all_preset_is_named_in_the_detailed_sentence() {
        let none: Vec<String> = Vec::new();
        let rules = entries(&["203.0.113.7"]);
        let deny: Vec<String> = Vec::new();
        for lang in [Lang::En, Lang::Zh] {
            let (free, denied, denier) = match lang {
                Lang::En => (
                    "unrestricted",
                    "network denied",
                    "network denied by the preset",
                ),
                Lang::Zh => ("不受限", "网络被", "网络被预设拒绝"),
            };
            for (present, list) in [(false, &none), (true, &rules)] {
                let facts = facts(present, list, Some(&deny));
                for mode in [Mode::WorkspaceWrite, Mode::FullAccess] {
                    let line = mode.consequence(lang, false, ShellRelease::None, &facts);
                    assert!(
                        line.contains(denied),
                        "{mode:?} in {lang:?} must state the deny: {line}"
                    );
                    assert!(
                        line.contains(denier),
                        "{mode:?} in {lang:?} must name the preset as the denier: {line}"
                    );
                    assert!(
                        !line.contains(free),
                        "{mode:?} in {lang:?} claims an unrestricted network a deny-all preset forbids: {line}"
                    );
                }
            }
        }
    }

    /// A preset's own list is the bound on every WRITABLE detailed sentence,
    /// intersected with the workspace's: entries narrow, an empty workspace
    /// file still wins.
    #[test]
    fn a_preset_list_bounds_the_detailed_sentence_and_intersects_the_workspace() {
        let none: Vec<String> = Vec::new();
        let rules = entries(&["203.0.113.7"]);
        let preset = entries(&["api.example.com"]);
        for (present, list) in [(false, &none), (true, &rules)] {
            let facts = facts(present, list, Some(&preset));
            assert_eq!(facts.reach(), NetworkReach::PresetAllowlist);
            for lang in [Lang::En, Lang::Zh] {
                let expected = if lang == Lang::En {
                    "network available, bounded by the preset allowlist"
                } else {
                    "网络可用，受预设白名单约束"
                };
                for mode in [Mode::WorkspaceWrite, Mode::FullAccess] {
                    let line = mode.consequence(lang, false, ShellRelease::None, &facts);
                    assert!(
                        line.contains(expected),
                        "{mode:?} in {lang:?} must say {expected:?}: {line}"
                    );
                }
            }
        }
        let denied_by_file = facts(true, &none, Some(&preset));
        assert_eq!(
            denied_by_file.reach(),
            NetworkReach::DeniedByWorkspace,
            "a workspace deny-all wins over a preset list: egress is intersected, never unioned"
        );
    }

    /// The Read Only DETAILED sentence states the SESSION tier's refusal, not a
    /// reach; the MENU row is the short qualifier and says none of it.
    #[test]
    fn the_read_only_consequence_states_the_session_refusal_not_an_allowlist() {
        let none: Vec<String> = Vec::new();
        let rules = entries(&["203.0.113.7"]);
        let preset = entries(&["api.example.com"]);
        for lang in [Lang::En, Lang::Zh] {
            let (hosted, refused, browser, pages, mcp, allowlist, open, actor_form) = match lang {
                Lang::En => (
                    "web search",
                    "is refused by Read Only",
                    "the browser",
                    "page fetches",
                    "MCP HTTP",
                    "workspace allowlist",
                    "network available",
                    "browser: network",
                ),
                Lang::Zh => (
                    "网页搜索",
                    "拒绝本地网络",
                    "浏览器",
                    "页面抓取",
                    "MCP HTTP",
                    "工作区白名单",
                    "网络可用",
                    "浏览器：网络",
                ),
            };
            let resolved = resolution(crate::caps::READ_ONLY, None);
            let mut lines: Vec<String> = Vec::new();
            for (present, list, preset_list) in [
                (false, &none, None),
                (true, &none, None),
                (true, &rules, None),
                (false, &none, Some(preset.as_slice())),
                (true, &rules, Some(preset.as_slice())),
            ] {
                let facts = facts(present, list, preset_list);
                lines.push(Mode::ReadOnly.consequence(lang, false, ShellRelease::None, &facts));
            }
            let line = &lines[0];
            for other in &lines[1..] {
                assert_eq!(
                    other, line,
                    "Read Only must not derive its reach from the workspace or preset: {other}"
                );
            }
            assert!(
                line.starts_with(&tr(lang, "permission.consequenceReadOnly")),
                "the detailed sentence starts with the short qualifier: {line}"
            );
            assert!(
                line.contains(hosted),
                "{lang:?} must name hosted search as available: {line}"
            );
            assert!(
                line.contains(refused),
                "{lang:?} must name Read Only as refusing the local network: {line}"
            );
            for named in [browser, pages, mcp] {
                assert!(
                    line.contains(named),
                    "{lang:?} must name {named:?} as refused, not omit it: {line}"
                );
            }
            assert!(
                !line.contains(allowlist),
                "{lang:?} must not carry the workspace-allowlist phrase for local traffic: {line}"
            );
            assert!(
                !line.contains(open),
                "{lang:?} must not claim the local network is available: {line}"
            );
            assert!(
                !line.contains(actor_form),
                "{lang:?} must not keep the old actor clause that claimed reach: {line}"
            );

            // The menu row is the short qualifier in every one of those states.
            let menu = rows(lang, &resolved);
            let row = menu
                .iter()
                .find(|row| row.mode == Mode::ReadOnly)
                .expect("the Read Only row");
            assert_eq!(
                row.text,
                format!(
                    "{} · {}",
                    Mode::ReadOnly.label(lang),
                    Mode::ReadOnly.qualifier(lang)
                ),
                "{lang:?} menu row stays scannable"
            );
            assert!(
                !row.text.contains(refused) && !row.text.contains(hosted),
                "{lang:?} menu row must not carry the detailed refusal: {}",
                row.text
            );
        }
    }

    /// Every row carries a label and its SHORT qualifier, and the current row is
    /// the effective mode rather than a request a preset already narrowed.
    #[test]
    fn the_rows_mark_the_effective_mode() {
        let plain = rows(Lang::En, &resolution(crate::caps::WORKSPACE_WRITE, None));
        assert_eq!(plain.len(), 3);
        let checked: Vec<&str> = plain
            .iter()
            .filter(|choice| choice.checked)
            .map(|choice| choice.mode.value())
            .collect();
        assert_eq!(checked, [crate::caps::WORKSPACE_WRITE]);
        for choice in &plain {
            assert!(
                choice.enabled,
                "without a ceiling every mode is available: {choice:?}"
            );
            assert!(
                choice.text.contains('·'),
                "each row pairs the label with a qualifier: {}",
                choice.text
            );
            assert!(
                choice.text.contains(&choice.mode.qualifier(Lang::En)),
                "and the qualifier is the short one: {}",
                choice.text
            );
            assert!(
                !choice.text.contains("network"),
                "the menu states no network reach: {}",
                choice.text
            );
        }

        let capped = rows(
            Lang::En,
            &resolution(crate::caps::FULL_ACCESS, Some(crate::caps::READ_ONLY)),
        );
        let marked: Vec<&str> = capped
            .iter()
            .filter(|choice| choice.checked)
            .map(|choice| choice.mode.value())
            .collect();
        assert_eq!(
            marked,
            [crate::caps::READ_ONLY],
            "a capped chat marks the mode the tools obey, not the request"
        );
        assert!(
            !capped[1].enabled,
            "a preset ceiling disables the rows above it"
        );
        assert!(!capped[2].enabled);
        assert!(
            capped[2].text.contains("Read Only"),
            "the disabled row says which mode the preset keeps: {}",
            capped[2].text
        );
    }

    /// A preset can only narrow: the effective mode never ranks above the
    /// requested one, for every ceiling the settings accept.
    #[test]
    fn a_preset_never_raises_the_mode() {
        for requested in MODES {
            for ceiling in [
                None,
                Some(crate::caps::READ_ONLY),
                Some(crate::caps::WORKSPACE_WRITE),
                Some(crate::caps::FULL_ACCESS),
            ] {
                let resolved = resolution(requested.value(), ceiling);
                assert!(
                    Mode::from_permission(&resolved.effective).rank() <= requested.rank(),
                    "{requested:?} with ceiling {ceiling:?} resolved to {}",
                    resolved.effective
                );
            }
        }
    }

    /// The card's line reads the resolved facts: a capped session says so, and
    /// a full-access session whose preset keeps the shell confined does not
    /// claim "no confinement". The companion menu row stays the short qualifier
    /// even when the card has a confinement story to tell.
    #[test]
    fn the_card_line_is_true_for_the_resolved_scope() {
        let workspace = resolution(crate::caps::WORKSPACE_WRITE, None);
        let sandbox = SandboxResolution::resolve(true, None, None, &workspace.effective);
        let line = card_mode_line(Lang::En, "Standard", &workspace, &sandbox);
        assert_eq!(
            line, "Standard · Confined to this workspace.",
            "the mode line states the resolved mode"
        );

        let full = resolution(crate::caps::FULL_ACCESS, None);
        let heel = SandboxResolution::resolve(
            true,
            Some(crate::settings::global::SandboxChoice::Heel),
            None,
            &full.effective,
        );
        let line = card_mode_line(Lang::En, "Elevated", &full, &heel);
        assert_eq!(
            line, "Elevated · Files open; shell confined.",
            "a forced heel is named instead of claiming no confinement: {line}"
        );
        let menu = rows(Lang::En, &full);
        let full_row = menu
            .iter()
            .find(|row| row.mode == Mode::FullAccess)
            .expect("the Full access row");
        assert_eq!(
            full_row.text, "Full access · Writes anywhere.",
            "the menu row stays scannable; the card above carries the confinement"
        );

        let capped = resolution(crate::caps::FULL_ACCESS, Some(crate::caps::WORKSPACE_WRITE));
        let sandbox = SandboxResolution::resolve(true, None, None, &capped.effective);
        let line = card_mode_line(Lang::En, "Standard", &capped, &sandbox);
        assert!(
            line.contains("Preset keeps Workspace Write"),
            "the cap is on the collapsed card too: {line}"
        );
    }

    /// The master switch changes what the card may claim: a Workspace Write
    /// card under it must not say the COMMANDS stay in the workspace, because
    /// heel is what confined them and the switch released it. The files half is
    /// unchanged, so the sentence keeps it.
    #[test]
    fn the_card_line_states_a_released_shell_when_the_switch_is_off() {
        let workspace = resolution(crate::caps::WORKSPACE_WRITE, None);
        let on = SandboxResolution::resolve(true, None, None, &workspace.effective);
        assert_eq!(
            card_mode_line(Lang::En, "Standard", &workspace, &on),
            "Standard · Confined to this workspace."
        );
        let off = SandboxResolution::resolve(false, None, None, &workspace.effective);
        let line = card_mode_line(Lang::En, "Standard", &workspace, &off);
        assert!(
            line.contains("Writes confined to this workspace"),
            "the files half is still stated: {line}"
        );
        assert!(
            line.contains("shell is unconfined") && line.contains("settings"),
            "and the half it lost is named, not omitted: {line}"
        );
        assert!(
            !line.contains("Confined to this workspace."),
            "the old all-confined sentence would be a false claim: {line}"
        );
        assert_ne!(
            card_mode_line(Lang::Zh, "Standard", &workspace, &off),
            line,
            "the sentence is localized"
        );
        let ro = resolution(crate::caps::READ_ONLY, None);
        let ro_off = SandboxResolution::resolve(false, None, None, &ro.effective);
        let ro_line = card_mode_line(Lang::En, "Read Only", &ro, &ro_off);
        assert!(
            ro_line.contains("no shell"),
            "Read Only names the half there is nothing to release: {ro_line}"
        );
        assert!(
            ro_line.contains("terminal is separate"),
            "and says the reader's terminal pane is a different seam: {ro_line}"
        );
        assert_ne!(
            ro_line,
            card_mode_line(
                Lang::En,
                "Read Only",
                &ro,
                &SandboxResolution::resolve(true, None, None, &ro.effective)
            ),
            "and it is not the switch-on line"
        );

        let full = resolution(crate::caps::FULL_ACCESS, None);
        let released = SandboxResolution::resolve(false, None, None, &full.effective);
        let released_line = card_mode_line(Lang::En, "Elevated", &full, &released);
        assert!(
            released_line.contains("full access released the shell"),
            "the switch changed nothing, so the release keeps its own attribution: {released_line}"
        );
        let preset_off = SandboxResolution::resolve(
            false,
            Some(crate::settings::global::SandboxChoice::Off),
            Some(crate::caps::FULL_ACCESS),
            &full.effective,
        );
        let preset_line = card_mode_line(Lang::En, "Elevated", &full, &preset_off);
        assert!(
            preset_line.contains("this preset turned the sandbox off"),
            "a preset's own widening is named as its own: {preset_line}"
        );
        let heel = SandboxResolution::resolve(
            true,
            Some(crate::settings::global::SandboxChoice::Heel),
            Some(crate::caps::FULL_ACCESS),
            &full.effective,
        );
        let overridden = SandboxResolution::resolve(
            false,
            Some(crate::settings::global::SandboxChoice::Heel),
            Some(crate::caps::FULL_ACCESS),
            &full.effective,
        );
        assert!(heel.heel && overridden.overrides_preset());
        let settings_line = card_mode_line(Lang::En, "Elevated", &full, &overridden);
        assert!(
            settings_line.contains("settings"),
            "the switch overriding a heel preset claims the switch: {settings_line}"
        );
        for (line, other) in [
            (&released_line, &preset_line),
            (&preset_line, &settings_line),
            (&settings_line, &released_line),
        ] {
            assert_ne!(line, other, "two release arms read alike: {line} / {other}");
        }
    }

    /// The MENU is a choice, not a briefing: each row is the reference's label
    /// and one very short qualifier, in both locales, with no network, egress,
    /// sandbox, proxy, MCP, browser, shell or terminal clause and no second line.
    #[test]
    fn the_permission_rows_stay_a_label_and_a_short_qualifier() {
        const ROW_MAX_CHARS: usize = 48;
        for (lang, expected) in [
            (
                Lang::En,
                [
                    "Read Only · Nothing written, no commands.",
                    "Workspace Write · Writes stay in this workspace.",
                    "Full access · Writes anywhere.",
                ],
            ),
            (
                Lang::Zh,
                [
                    "仅可查看 · 不写入，不执行命令。",
                    "工作区内修改 · 写入限于此工作区。",
                    "完全权限 · 可写入任意位置。",
                ],
            ),
        ] {
            let resolved = resolution(crate::caps::WORKSPACE_WRITE, None);
            let menu = rows(lang, &resolved);
            let texts: Vec<&str> = menu.iter().map(|row| row.text.as_str()).collect();
            assert_eq!(
                texts, expected,
                "{lang:?} rows are the label and the short qualifier"
            );
            for row in &menu {
                assert!(
                    row.text.chars().count() <= ROW_MAX_CHARS,
                    "{lang:?} row is longer than {ROW_MAX_CHARS}: {}",
                    row.text
                );
                assert!(!row.text.contains('\n'), "one line: {}", row.text);
                assert_eq!(
                    row.text.matches(" · ").count(),
                    1,
                    "one label separator: {}",
                    row.text
                );
                let lowered = row.text.to_lowercase();
                for banned in [
                    "network",
                    "egress",
                    "sandbox",
                    "proxy",
                    "mcp",
                    "browser",
                    "allowlist",
                    "shell",
                    "terminal",
                    "网络",
                    "白名单",
                    "沙箱",
                    "代理",
                    "浏览器",
                    "终端",
                ] {
                    assert!(
                        !lowered.contains(banned),
                        "{lang:?} row names {banned:?}: {}",
                        row.text
                    );
                }
            }
        }

        // A capped row keeps the same shape: the tail says which mode the
        // preset keeps, without turning into a sentence.
        let capped = rows(
            Lang::En,
            &resolution(crate::caps::FULL_ACCESS, Some(crate::caps::READ_ONLY)),
        );
        for row in &capped {
            assert!(
                row.text.chars().count() <= ROW_MAX_CHARS,
                "capped row is longer than {ROW_MAX_CHARS}: {}",
                row.text
            );
        }
    }

    /// The released-shell truth survived the copy round, in the DETAILED
    /// sentence the Settings pane reads; the MENU row stays short.
    #[test]
    fn the_released_shell_lives_in_the_detailed_sentence_not_the_menu() {
        let workspace = resolution(crate::caps::WORKSPACE_WRITE, None);
        let none: Vec<String> = Vec::new();
        let open = absent(&none);

        let detailed =
            Mode::WorkspaceWrite.consequence(Lang::En, false, ShellRelease::Settings, &open);
        assert!(
            detailed.contains("Writes stay in this workspace"),
            "the files half is still stated: {detailed}"
        );
        assert!(
            detailed.contains("shell and terminal run unconfined"),
            "and the released half is named, not omitted: {detailed}"
        );
        assert!(
            detailed.contains("not bounded by the workspace egress allowlist"),
            "the network clause stops claiming a proxy that is not there: {detailed}"
        );
        let zh = Mode::WorkspaceWrite.consequence(Lang::Zh, false, ShellRelease::Settings, &open);
        assert!(
            zh.contains("不受沙箱限制"),
            "the Chinese sentence carries the same fact: {zh}"
        );
        assert_ne!(zh, detailed, "the sentence is localized");

        // The menu carries none of it, in either locale.
        for lang in [Lang::En, Lang::Zh] {
            let menu = rows(lang, &workspace);
            assert_eq!(menu.len(), 3, "still one row per mode");
            for row in &menu {
                let lowered = row.text.to_lowercase();
                assert!(
                    !lowered.contains("sandbox")
                        && !lowered.contains("unconfined")
                        && !lowered.contains("沙箱")
                        && !lowered.contains("不受"),
                    "the menu row must not carry the release: {}",
                    row.text
                );
            }
        }
    }
}
