use std::collections::BTreeMap;

use octara::prelude::*;
use octara_kit::{disclosure, text_area, text_field};
use octoii_core::catalog::{McpConfig, McpTransport};
use octoii_ui_core::{
    App,
    design::{inputs::SegmentedPill, keyed_by},
};

use crate::{
    action_button,
    settings::{Draft, LeaveGuard},
};

#[derive(Clone, Copy, Eq, PartialEq)]
enum Transport {
    Stdio,
    Http,
}

#[derive(Clone, Eq, PartialEq)]
enum Target {
    New,
    Existing(String),
}

#[derive(Clone, Copy)]
struct Editor {
    target: Signal<Option<Target>>,
    name: Signal<String>,
    transport: Signal<Transport>,
    address: Signal<String>,
    args: Signal<String>,
    env: Signal<BTreeMap<String, String>>,
    bearer: Signal<String>,
    original: Signal<McpDraft>,
    saving: Signal<bool>,
    error: Signal<Option<&'static str>>,
}

#[derive(Clone, Eq, PartialEq)]
struct McpDraft {
    name: String,
    transport: Transport,
    address: String,
    args: String,
    bearer: String,
}

impl McpDraft {
    fn empty() -> Self {
        Self {
            name: String::new(),
            transport: Transport::Stdio,
            address: String::new(),
            args: String::new(),
            bearer: String::new(),
        }
    }
}

impl Editor {
    fn new(b: &mut BuildCx<'_>) -> Self {
        Self {
            target: b.signal(None),
            name: b.signal(String::new()),
            transport: b.signal(Transport::Stdio),
            address: b.signal(String::new()),
            args: b.signal(String::new()),
            env: b.signal(BTreeMap::new()),
            bearer: b.signal(String::new()),
            original: b.signal(McpDraft::empty()),
            saving: b.signal(false),
            error: b.signal(None),
        }
    }

    fn open_new(self, w: &mut WriteCx<'_>) {
        w.set(self.target, Some(Target::New));
        w.set(self.original, McpDraft::empty());
        w.set(self.error, None);
        w.set(self.name, String::new());
        w.set(self.transport, Transport::Stdio);
        w.set(self.address, String::new());
        w.set(self.args, String::new());
        w.set(self.env, BTreeMap::new());
        w.set(self.bearer, String::new());
    }

    fn open_existing(self, w: &mut WriteCx<'_>, name: String, config: McpConfig) {
        self.open_new(w);
        w.set(self.target, Some(Target::Existing(name)));
        match config.transport {
            McpTransport::Stdio { program, args, env } => {
                w.set(self.address, program);
                w.set(
                    self.args,
                    serde_json::to_string(&args).expect("strings serialize as JSON"),
                );
                w.set(self.env, env);
            }
            McpTransport::Http {
                endpoint,
                bearer_secret,
            } => {
                w.set(self.transport, Transport::Http);
                w.set(self.address, endpoint);
                w.set(self.bearer, bearer_secret.unwrap_or_default());
            }
        }
        let original = w.read(|r| self.draft(r));
        w.set(self.original, original);
    }

    fn draft(self, r: &mut ReadCx<'_>) -> McpDraft {
        McpDraft {
            name: r.get(self.name),
            transport: r.get(self.transport),
            address: r.get(self.address),
            args: r.get(self.args),
            bearer: r.get(self.bearer),
        }
    }

    fn config(self, w: &mut WriteCx<'_>) -> Result<McpConfig, &'static str> {
        let address = w.get(self.address).trim().to_owned();
        let transport = match w.get(self.transport) {
            Transport::Stdio => {
                let arguments = w.get(self.args);
                let args = if arguments.trim().is_empty() {
                    Vec::new()
                } else {
                    serde_json::from_str(&arguments)
                        .map_err(|_| "Enter program arguments as a JSON array of strings")?
                };
                McpTransport::Stdio {
                    program: address,
                    args,
                    env: w.get(self.env),
                }
            }
            Transport::Http => {
                let bearer = w.get(self.bearer).trim().to_owned();
                McpTransport::Http {
                    endpoint: address,
                    bearer_secret: (!bearer.is_empty()).then_some(bearer),
                }
            }
        };
        Ok(McpConfig { transport })
    }
}

#[derive(Clone, Eq, PartialEq)]
enum Health {
    Unchecked,
    Checking,
    Healthy(Vec<String>),
    Error(String),
}

impl Health {
    fn label(&self) -> &'static str {
        match self {
            Self::Unchecked => "Not checked",
            Self::Checking => "Checking…",
            Self::Healthy(_) => "Healthy",
            Self::Error(_) => "Error",
        }
    }
}

pub(crate) fn mcp(b: &mut BuildCx<'_>, app: App, guard: LeaveGuard) -> El {
    let editor = Editor::new(b);
    guard.track(b, Draft::Mcp, move |r| {
        r.get(editor.target).is_some() && r.get(editor.original) != editor.draft(r)
    });
    let list = b.derive_list(move |r| {
        r.with(app.data.catalog, |catalog| {
            catalog
                .mcp_servers
                .iter()
                .map(|(name, config)| (name.clone(), config.clone()))
                .collect()
        })
    });
    col()
        .min_w(0.0)
        .gap_3()
        .child(
            row()
                .align(AlignItems::Center)
                .gap_2()
                .child(
                    text("MCP servers")
                        .role(Role::Heading)
                        .level(3)
                        .text_sm()
                        .text_weight(600)
                        .grow(1.0),
                )
                .child(
                    action_button("Add server", move |w| editor.open_new(w))
                        .test_id("mcp-add-server")
                        .disabled(move |r: &mut ReadCx<'_>| r.get(editor.target).is_some()),
                ),
        )
        .child(show(
            move |r| r.len(list) == 0,
            move |_| muted("No servers configured"),
        ))
        .child(each(list, move |_, key, entry| {
            let name = key.clone();
            col().child(keyed_by(
                "mcp-server",
                move |r| r.try_get(entry),
                move |b, config| {
                    config
                        .as_ref()
                        .map(|config| server_row(b, app, editor, &name, config))
                        .unwrap_or_else(col)
                },
            ))
        }))
        .child(show(
            move |r| r.get(editor.target).is_some(),
            move |b| editor_form(b, app, editor),
        ))
}

fn server_row(b: &mut BuildCx<'_>, app: App, editor: Editor, name: &str, config: &McpConfig) -> El {
    let open = b.signal(false);
    let health = b.signal(Health::Unchecked);
    let (transport, address) = match &config.transport {
        McpTransport::Stdio { program, .. } => ("Stdio", program),
        McpTransport::Http { endpoint, .. } => ("HTTP", endpoint),
    };
    let details = format!("{transport}  ·  {address}");
    let edit_name = name.to_owned();
    let edit_config = config.clone();
    let probe_name = name.to_owned();
    b.watch(
        move |r| r.get(open),
        move |w, expanded, _| {
            if *expanded && w.get(health) == Health::Unchecked {
                probe(w, app, &probe_name, health);
            }
        },
    );
    let refresh_name = name.to_owned();
    let remove_name = name.to_owned();
    col().pt(sp(2.0)).gap_2().child(
        disclosure(open)
            .id(format!("mcp-{name}"))
            .w(rel(1.0))
            .min_w(0.0)
            .header(
                row()
                    .align(AlignItems::Center)
                    .gap_2()
                    .child(text(name.to_owned()).text_weight(550))
                    .child(muted(bind(move |r| {
                        r.with(health, |health| health.label())
                    }))),
            )
            .content(move |_| {
                col()
                    .min_w(0.0)
                    .pl(16.0)
                    .gap_2()
                    .child(muted(details.clone()))
                    .child(keyed_by(
                        "mcp-health",
                        move |r| r.get(health),
                        move |_, current| match current {
                            Health::Healthy(tools) if tools.is_empty() => {
                                muted("No tools published")
                            }
                            Health::Healthy(tools) => col()
                                .min_w(0.0)
                                .gap_2()
                                .children(tools.iter().cloned().map(muted)),
                            Health::Error(error) => muted(error.clone()),
                            _ => col(),
                        },
                    ))
                    .child(
                        row()
                            .wrap(FlexWrap::Wrap)
                            .gap_2()
                            .child(
                                action_button("Refresh", {
                                    let name = refresh_name.clone();
                                    move |w| probe(w, app, &name, health)
                                })
                                .disabled(
                                    move |r: &mut ReadCx<'_>| r.get(health) == Health::Checking,
                                ),
                            )
                            .child(
                                action_button("Edit", {
                                    let name = edit_name.clone();
                                    let config = edit_config.clone();
                                    move |w| editor.open_existing(w, name.clone(), config.clone())
                                })
                                .disabled(move |r: &mut ReadCx<'_>| r.get(editor.target).is_some()),
                            )
                            .child(action_button("Remove", {
                                let name = remove_name.clone();
                                move |w| {
                                    let name = name.clone();
                                    let runtime = app.runtime(w);
                                    app.run(
                                        w,
                                        "Remove MCP server",
                                        async move { runtime.remove_mcp(&name).await },
                                        |_, ()| {},
                                    );
                                }
                            })),
                    )
            }),
    )
}

fn probe(w: &mut WriteCx<'_>, app: App, name: &str, health: Signal<Health>) {
    w.set(health, Health::Checking);
    let name = name.to_owned();
    let runtime = app.runtime(w);
    app.run(
        w,
        "Check MCP connection",
        async move {
            let result = runtime.mcp_tool_names(&name).await;
            Ok::<_, std::convert::Infallible>(match result {
                Ok(tools) => Health::Healthy(tools),
                Err(error) => Health::Error(error.to_string()),
            })
        },
        move |w, result| {
            if w.try_get(health).is_some() {
                w.set(health, result);
            }
        },
    );
}

fn editor_form(b: &mut BuildCx<'_>, app: App, editor: Editor) -> El {
    let transport = SegmentedPill::new(
        "mcp-transport",
        "Transport",
        editor.transport.into(),
        [
            (Transport::Stdio, "Stdio", "stdio"),
            (Transport::Http, "HTTP", "http"),
        ],
    )
    .build(b);
    col()
        .pt(sp(2.0))
        .gap_2()
        .child(show(
            move |r| r.get(editor.target) == Some(Target::New),
            move |_| field(editor.name, editor.saving, "Server name", "Server name"),
        ))
        .child(transport.disabled_when(editor.saving))
        .child(keyed_by(
            "mcp-transport-details",
            move |r| r.get(editor.transport),
            move |_, transport| match transport {
                Transport::Stdio => col()
                    .gap_2()
                    .child(field(
                        editor.address,
                        editor.saving,
                        "Program",
                        "/path/to/program",
                    ))
                    .child(
                        text_area(editor.args.into())
                            .build()
                            .disabled_when(editor.saving)
                            .rows(2, 4)
                            .label("Program arguments")
                            .placeholder(r#"["--stdio"]"#),
                    ),
                Transport::Http => col()
                    .gap_2()
                    .child(field(
                        editor.address,
                        editor.saving,
                        "Endpoint",
                        "https://example.org/mcp",
                    ))
                    .child(field(
                        editor.bearer,
                        editor.saving,
                        "Bearer vault key",
                        "Optional",
                    )),
            },
        ))
        .child(show(
            move |r| r.get(editor.error).is_some(),
            move |_| {
                text(bind(move |r| r.get(editor.error).unwrap_or_default()))
                    .role(Role::Status)
                    .live(Live::Polite)
                    .text_color(ColorToken::Danger)
            },
        ))
        .child(
            row()
                .gap_2()
                .child(
                    action_button("Save server", move |w| save_server(w, app, editor))
                        .test_id("mcp-save-server")
                        .disabled_when(editor.saving),
                )
                .child(
                    action_button("Cancel", move |w| w.set(editor.target, None))
                        .disabled_when(editor.saving),
                ),
        )
}

fn save_server(w: &mut WriteCx<'_>, app: App, editor: Editor) {
    if w.get(editor.saving) {
        return;
    }
    let Some(target) = w.get(editor.target) else {
        return;
    };
    let name = match target {
        Target::New => w.get(editor.name).trim().to_owned(),
        Target::Existing(name) => name,
    };
    if name.is_empty() {
        w.set(editor.error, Some("Enter a server name"));
        return;
    }
    let config = match editor.config(w) {
        Ok(config) => config,
        Err(message) => {
            w.set(editor.error, Some(message));
            return;
        }
    };
    let runtime = app.runtime(w);
    w.set(editor.saving, true);
    w.set(editor.error, None);
    w.spawn_in(app.scope, "Save MCP server", move |task| async move {
        let result = runtime.set_mcp(&name, &config).await;
        task.write(move |w| {
            if w.try_get(editor.saving).is_none() {
                return;
            }
            w.set(editor.saving, false);
            match result {
                Ok(()) => w.set(editor.target, None),
                Err(error) => app.report(w, error),
            }
        });
    });
}

fn field(
    signal: Signal<String>,
    saving: Signal<bool>,
    label: &'static str,
    placeholder: &'static str,
) -> El {
    col().child(
        text_field(signal.into())
            .build()
            .disabled_when(saving)
            .label(label)
            .placeholder(placeholder),
    )
}

fn muted(value: impl IntoText) -> El {
    text(value).text_sm().text_color(ColorToken::TextMuted)
}
