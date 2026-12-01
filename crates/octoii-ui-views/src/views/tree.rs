use std::{collections::BTreeMap, sync::Arc};

use octara::prelude::*;
use octara_headless::{SelectionModel, TreeViewState, data::tree_view::TreeItem};
use octara_icons as icons;
use octara_kit::{DrawerSide, DrawerState, drawer, tree_view};
use octoii_ui_core::{App, design::workbench::telemetry, state::WorkbenchPaneWidth};

use super::ScrollBookmark;

pub(super) fn workbench_wide(b: &mut BuildCx<'_>, app: App) -> Memo<bool> {
    const WIDE_PANE: f32 = 650.0;
    let viewport = b.viewport();
    let width = b.context::<WorkbenchPaneWidth>();
    b.memo(move |r| {
        let pane = match width {
            Some(width) => r.get(width.0),
            None => r.get(viewport).size.width,
        };
        !r.get(app.layout.compact) && pane >= WIDE_PANE
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ChangeCount {
    pub added: u64,
    pub removed: u64,
}

struct Node<T> {
    branches: BTreeMap<String, Node<T>>,
    leaves: BTreeMap<String, T>,
}

impl<T> Default for Node<T> {
    fn default() -> Self {
        Self {
            branches: BTreeMap::new(),
            leaves: BTreeMap::new(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct TreeEntry<T> {
    pub path: String,
    pub parent: Option<String>,
    pub name: String,
    pub value: Option<T>,
}

pub(super) fn project_files<'a, T>(
    paths: impl IntoIterator<Item = (&'a str, T)>,
) -> Vec<TreeEntry<T>> {
    let mut root = Node::default();
    for (path, value) in paths {
        let mut node = &mut root;
        let mut parts = path.split('/').peekable();
        while let Some(name) = parts.next() {
            if parts.peek().is_none() {
                node.leaves.insert(name.to_owned(), value);
                break;
            }
            node = node.branches.entry(name.to_owned()).or_default();
        }
    }
    let mut rows = Vec::new();
    flatten(root, None, &mut rows);
    rows
}

fn flatten<T>(node: Node<T>, parent: Option<&str>, rows: &mut Vec<TreeEntry<T>>) {
    let full_path = |name: &str| match parent {
        Some(parent) => format!("{parent}/{name}"),
        None => name.to_owned(),
    };
    for (mut name, mut branch) in node.branches {
        while branch.leaves.is_empty() && branch.branches.len() == 1 {
            let (part, next) = branch.branches.pop_first().expect("single directory child");
            name.push('/');
            name.push_str(&part);
            branch = next;
        }
        let path = full_path(&name);
        rows.push(TreeEntry {
            path: path.clone(),
            parent: parent.map(str::to_owned),
            name,
            value: None,
        });
        flatten(branch, Some(&path), rows);
    }
    rows.extend(node.leaves.into_iter().map(|(name, value)| TreeEntry {
        path: full_path(&name),
        parent: parent.map(str::to_owned),
        name,
        value: Some(value),
    }));
}

#[derive(Clone, Copy)]
pub(super) struct TreeNavigation {
    expanded: Signal<Option<Vec<String>>>,
    scroll: ScrollBookmark<String>,
    pub jump: Signal<bool>,
}

impl TreeNavigation {
    pub fn new(b: &mut BuildCx<'_>) -> Self {
        Self {
            expanded: b.signal(None),
            scroll: ScrollBookmark::new(b),
            jump: b.signal(false),
        }
    }

    pub fn drawer<V: IntoView + 'static>(
        self,
        b: &mut BuildCx<'_>,
        id: &'static str,
        body: impl Fn(&mut BuildCx<'_>) -> V + 'static,
    ) -> El {
        let state = DrawerState::new(b, self.jump, DrawerSide::Right, 320.0);
        drawer(state)
            .test_id(id)
            .width(320.0)
            .title("Jump to File")
            .content(move |b| col().h(360.).min_h(0).child(body(b)))
            .build()
    }
}

#[derive(Clone, Copy)]
pub(super) struct TreeStyle {
    pub id: &'static str,
    pub path_id: &'static str,
    pub label: &'static str,
}

#[ui]
pub(super) fn tree_rail() -> El {
    col()
        .w(172)
        .shrink(0.)
        .border_r(1.)
        .border_color(ColorToken::BorderSubtle)
}

pub(super) fn file_tree<T>(
    b: &mut BuildCx<'_>,
    nav: TreeNavigation,
    rows: &[TreeEntry<T>],
    selection: Binding<Option<String>>,
    style: TreeStyle,
    counts: impl Fn(&T) -> Option<ChangeCount>,
) -> El {
    let selected = b.read(|r| r.get(selection));
    let defaults = rows
        .iter()
        .filter(|row| {
            row.value.is_none()
                && (row.parent.is_none()
                    || selected.as_ref().is_some_and(|path| {
                        path.strip_prefix(&row.path)
                            .is_some_and(|suffix| suffix.starts_with('/'))
                    }))
        })
        .map(|row| row.path.clone())
        .collect::<Vec<_>>();
    let expanded = b.binding(
        move |r| r.get(nav.expanded).unwrap_or_else(|| defaults.clone()),
        move |w, keys| w.set(nav.expanded, Some(keys)),
    );
    let items = b.list_from(rows.iter().map(|row| {
        let mut item = TreeItem::new(&row.name);
        item.parent = row.parent.clone();
        (row.path.clone(), item)
    }));
    let leaves = Arc::new(
        rows.iter()
            .filter_map(|row| Some((row.path.clone(), counts(row.value.as_ref()?))))
            .collect::<BTreeMap<_, _>>(),
    );
    let paths = leaves.clone();
    let selected_leaf = b.binding(
        // The drawer accepts a navigation target even if its file is already active.
        move |r| {
            if r.get(nav.jump) {
                None
            } else {
                r.get(selection)
            }
        },
        move |w, path: Option<String>| {
            if path.as_ref().is_some_and(|path| paths.contains_key(path)) {
                w.set(selection, path);
            }
        },
    );
    let tree = TreeViewState::new(b, items, expanded, SelectionModel::Single(selected_leaf));
    tree_view(tree)
        .test_id(style.id)
        .label(style.label)
        .grow(1.)
        .basis(0)
        .p(0.0)
        .px_2()
        .py_1()
        .virtualized(
            VirtualOptions {
                estimated_row_height: 26.0,
                ..VirtualOptions::default()
            }
            .extent_cache(nav.scroll.cache(b, ())),
        )
        .style_row(|style| style.w(rel(1.0)).px_2().py_0().min_h(26))
        .row(move |b, path, row_signal| {
            let Some(details) = b.read(|r| r.try_get(row_signal)) else {
                return el();
            };
            let path = path.clone();
            let counts = leaves.get(&path).copied().flatten();
            let content = row()
                .align(AlignItems::Center)
                .gap(5)
                .pl((details.depth * 12) as f32)
                .when(When::Touch, |style| style.min_h(44))
                .child(keyed(
                    move |r| {
                        r.try_with(row_signal, |row| match (row.has_children, row.expanded) {
                            (true, true) => "expanded",
                            (true, false) => "collapsed",
                            _ => "leaf",
                        })
                        .unwrap_or("leaf")
                    },
                    move |_, branch| {
                        let glyph = match *branch {
                            "expanded" => icons::FOLDER_OPEN,
                            "collapsed" => icons::FOLDER,
                            _ if counts.is_some() => icons::FILE_DIFF,
                            _ => icons::FILE_CODE,
                        };
                        icon(glyph.into())
                            .size(13)
                            .text_color(ColorToken::TextMuted)
                            .a11y_hidden()
                    },
                ))
                .child(
                    text(details.item.label)
                        .text_size(FontSizeToken::Sm)
                        .min_w(0)
                        .grow(1.)
                        .text_overflow(TextOverflow::Ellipsis),
                )
                .children(counts.map(change_count))
                .test_id(format!("{}{path}", style.path_id));
            if details.has_children {
                content.on_press(move |w| {
                    let open = w.try_with(row_signal, |row| row.expanded).unwrap_or(false);
                    tree.set_expanded(w, &path, !open);
                })
            } else {
                content
            }
        })
        .build(b)
        .contain_content()
        .scroll_policy(ScrollPolicy {
            axes: ScrollAxes::Y,
            anchor: ScrollAnchorPolicy::MaintainFirstVisible,
            ..ScrollPolicy::default()
        })
}

fn change_count(counts: ChangeCount) -> El {
    row()
        .gap(3)
        .shrink(0.)
        .children(
            (counts.added > 0)
                .then(|| telemetry(format!("+{}", counts.added)).text_color(ColorToken::Success)),
        )
        .children(
            (counts.removed > 0)
                .then(|| telemetry(format!("−{}", counts.removed)).text_color(ColorToken::Danger)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_projection_compresses_single_branch_chains_with_sorted_directory_keys() {
        let paths = [
            "z.txt",
            "src/impl/hash/b.rs",
            "src/impl/hash/a.rs",
            "docs/usage.md",
            "a.txt",
        ];
        let rows = project_files(
            paths
                .into_iter()
                .enumerate()
                .map(|(index, path)| (path, index)),
        );
        let entries = rows
            .iter()
            .map(|row| (row.path.as_str(), row.name.as_str(), row.parent.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(
            entries,
            [
                ("docs", "docs", None),
                ("docs/usage.md", "usage.md", Some("docs")),
                ("src/impl/hash", "src/impl/hash", None),
                ("src/impl/hash/a.rs", "a.rs", Some("src/impl/hash")),
                ("src/impl/hash/b.rs", "b.rs", Some("src/impl/hash")),
                ("a.txt", "a.txt", None),
                ("z.txt", "z.txt", None),
            ]
        );
        assert_eq!(rows[3].value, Some(2));
    }

    #[test]
    fn jump_drawer_selects_a_file_from_its_native_tree() {
        use octara_inspect::{AgentAction, AgentCommand, AgentRequest, HeadlessDriver};
        use octara_kit::button;

        let mut driver = HeadlessDriver::default();
        let selected = driver
            .app_mut()
            .build(|b| b.signal(None::<String>))
            .unwrap();
        let window = driver
            .app_mut()
            .open_window(WindowOptions::default(), move |b| {
                let nav = TreeNavigation::new(b);
                let selection = b.binding(
                    move |r| r.get(selected),
                    move |w, path| {
                        w.set(selected, path);
                        w.set(nav.jump, false);
                    },
                );
                let rows = project_files([("src/core/lib.rs", ())]);
                col()
                    .child(
                        button("Jump to File")
                            .test_id("jump")
                            .on_press(move |w| w.set(nav.jump, true)),
                    )
                    .child(nav.drawer(b, "jump-drawer", move |b| {
                        file_tree(
                            b,
                            nav,
                            &rows,
                            selection,
                            TreeStyle {
                                id: "files",
                                label: "Files",
                                path_id: "file-",
                            },
                            |_| None,
                        )
                    }))
            })
            .unwrap();
        let press = |driver: &mut HeadlessDriver, id: &str| {
            let tree = driver.app().runtime().window(window).unwrap().tree();
            let [node] = tree.test_ids(id) else {
                panic!("missing {id}")
            };
            let target = tree.guard(*node);
            let receipt = driver.execute(AgentRequest::new(
                Some(window),
                AgentCommand::Act {
                    target,
                    action: AgentAction::Accessibility {
                        action: A11yAction::Press,
                    },
                },
            ));
            assert!(receipt.ok, "{receipt:?}");
        };
        press(&mut driver, "jump");
        press(&mut driver, "file-src/core/lib.rs");
        let path = driver.app_mut().update(|w| w.get(selected)).unwrap();
        assert_eq!(path.as_deref(), Some("src/core/lib.rs"));
        let settle = |driver: &mut HeadlessDriver| {
            let ready = driver.app().runtime().now() + std::time::Duration::from_millis(500);
            driver.advance_to(ready).unwrap();
        };
        settle(&mut driver);
        press(&mut driver, "jump");
        press(&mut driver, "file-src/core/lib.rs");
        settle(&mut driver);
        let tree = driver.app().runtime().window(window).unwrap().tree();
        assert!(
            tree.front_modal().is_none(),
            "selecting the current file closes Jump to File"
        );
    }
}
