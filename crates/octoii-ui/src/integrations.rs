//! Top-level Skills & MCP Integrations page.

use std::collections::BTreeMap;

use octara::prelude::*;
use octara_kit::{ButtonVariant, Size as ControlSize, button, text_area, text_field};
use octoii_core::catalog::{McpConfig, McpTransport};

use crate::{
    App,
    design::{
        controls::themed_control,
        surface::{feature_page, hairline_divider, section_heading, themed_color},
        tokens::{SPACE_2, SPACE_3, SPACE_4},
    },
};

fn action_button(app: App, label: &'static str, click: impl Fn(&mut WriteCx<'_>) + 'static) -> El {
    themed_control(
        app,
        button(label, ControlSize::Sm, ButtonVariant::Secondary),
    )
    .on_press(click)
}

pub(crate) fn integrations(b: &mut BuildCx<'_>, app: App) -> El {
    let list = b.derive_list(move |r| {
        r.get(app.data.catalog)
            .mcp_servers
            .iter()
            .map(|(name, endpoint)| (name.clone(), (name.clone(), endpoint.clone())))
            .collect()
    });
    let name = b.signal(String::new());
    let endpoint = b.signal(String::new());
    let args = b.signal(String::new());
    let bearer = b.signal(String::new());
    let tools = b.signal(BTreeMap::<String, Vec<String>>::new());

    let mcp_section = col()
        .gap(SPACE_3)
        .child(section_heading("MCP servers"))
        .child(each(list, move |_, id, entry| {
            let id = id.clone();
            let server = id.clone();
            let list_id = id.clone();
            col()
                .gap(SPACE_2)
                .child(
                    row()
                        .gap(SPACE_2)
                        .align(AlignItems::Center)
                        .min_w(0.0)
                        .child(
                            text(bind(move |r| {
                                entry.with(r, |value| {
                                    value
                                        .map(|(name, endpoint)| format!("{name}  ·  {endpoint}"))
                                        .unwrap_or_default()
                                })
                            }))
                            .grow(1.0)
                            .min_w(0.0)
                            .text_size(13.0)
                            .text_color(themed_color(app, ColorToken::TextMuted)),
                        )
                        .child(action_button(app, "List tools", move |w| {
                            let runtime = app.runtime(w);
                            let server = server.clone();
                            let id = server.clone();
                            app.run(
                                w,
                                "List MCP tools",
                                async move { runtime.mcp_tool_names(&server).await },
                                move |w, names| {
                                    w.update(tools, |tools| {
                                        tools.insert(id, names);
                                    });
                                },
                            );
                        }))
                        .child(action_button(app, "Remove", move |w| {
                            let id = id.clone();
                            let runtime = app.runtime(w);
                            app.run(
                                w,
                                "Remove MCP server",
                                async move { runtime.remove_mcp(&id).await },
                                |_, ()| {},
                            );
                        })),
                )
                .child(
                    text(bind(move |r| {
                        r.with(tools, |tools| {
                            tools
                                .get(&list_id)
                                .map(|names| {
                                    if names.is_empty() {
                                        "No tools published".into()
                                    } else {
                                        names.join(" · ")
                                    }
                                })
                                .unwrap_or_default()
                        })
                    }))
                    .text_size(12.0)
                    .text_color(themed_color(app, ColorToken::TextMuted)),
                )
        }))
        .child(
            themed_control(app, text_field(name.into()))
                .label("Server name")
                .placeholder("Server name"),
        )
        .child(
            themed_control(app, text_field(endpoint.into()))
                .label("Program or endpoint")
                .placeholder("/path/to/program or https://endpoint"),
        )
        .child(
            themed_control(app, text_area(args.into()))
                .rows(2, 3)
                .label("Stdio arguments")
                .placeholder("Stdio arguments, one per line"),
        )
        .child(
            themed_control(app, text_field(bearer.into()))
                .label("Bearer secret name")
                .placeholder("Vault key for optional HTTP credential"),
        )
        .child(
            action_button(app, "Add MCP server", move |w| {
                let name = w.get(name).trim().to_owned();
                let endpoint = w.get(endpoint).trim().to_owned();
                let transport =
                    if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
                        let bearer = w.get(bearer).trim().to_owned();
                        McpTransport::Http {
                            endpoint,
                            bearer_secret: (!bearer.is_empty()).then_some(bearer),
                        }
                    } else {
                        McpTransport::Stdio {
                            program: endpoint,
                            args: w.get(args).lines().map(str::to_owned).collect(),
                            env: BTreeMap::new(),
                        }
                    };
                let runtime = app.runtime(w);
                app.run(
                    w,
                    "Add MCP server",
                    async move { runtime.set_mcp(&name, &McpConfig { transport }).await },
                    |_, ()| {},
                );
            })
            .align_self(AlignItems::Start),
        );

    let body = col()
        .w(rel(1.0))
        .max_w(680.0)
        .align_self(AlignItems::Center)
        .px(SPACE_4)
        .py(SPACE_4)
        .gap(SPACE_4)
        .child(skills(b, app))
        .child(hairline_divider(app))
        .child(mcp_section);

    feature_page(b, app, "Skills & MCP", "integrations").child(body)
}

fn skills(b: &mut BuildCx<'_>, app: App) -> El {
    let saved = b.signal(Vec::<octoii_core::memory::MemoryEntry>::new());
    let title = b.signal(String::new());
    let instructions = b.signal(String::new());
    b.spawn("Load skills", move |task| async move {
        let Some(runtime) = task.write(|w| app.runtime(w)) else {
            return;
        };
        if let Ok(skills) = runtime.skills().await {
            task.write(|w| w.set(saved, skills));
        }
    });
    let list = b.derive_list(move |r| {
        r.with(saved, |entries| {
            entries
                .iter()
                .map(|entry| (entry.id.clone(), entry.title.clone()))
                .collect()
        })
    });
    col()
        .gap(SPACE_3)
        .child(section_heading("Skills"))
        .child(each(list, move |_, _, entry| {
            text(bind(move |r| entry.read(r).unwrap_or_default())).text_size(13.5)
        }))
        .child(
            themed_control(app, text_field(title.into()))
                .label("Skill name")
                .placeholder("Skill name"),
        )
        .child(
            themed_control(app, text_area(instructions.into()))
                .rows(2, 5)
                .label("Skill instructions")
                .placeholder("Reusable instructions"),
        )
        .child(
            action_button(app, "Save skill", move |w| {
                let name = w.get(title);
                let body = w.get(instructions);
                let runtime = app.runtime(w);
                app.run(
                    w,
                    "Save skill",
                    async move {
                        runtime.save_skill(name, body).await?;
                        runtime.skills().await
                    },
                    move |w, skills| {
                        w.set(saved, skills);
                        w.set(title, String::new());
                        w.set(instructions, String::new());
                    },
                );
            })
            .align_self(AlignItems::Start),
        )
}
