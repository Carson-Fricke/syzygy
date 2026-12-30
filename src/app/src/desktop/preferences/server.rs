//! Named fields for the two transports accepted by the shared MCP client.
use super::*;
use serde_json::{Value, json};

pub(super) struct ServerForm {
    pub remote: bool,
    all_tools: bool,
    pub url: Entity<InputState>,
    token: Entity<InputState>,
    pub command: Entity<InputState>,
    arguments: Entity<InputState>,
    tools: Entity<InputState>,
}

fn strings(input: &Entity<InputState>, cx: &App) -> crate::Result<Value> {
    let text = input.read(cx).value();
    let list: Vec<String> = if text.trim().is_empty() {
        vec![]
    } else {
        serde_json::from_str(&text)?
    };
    Ok(json!(list))
}

impl ServerForm {
    pub fn new(
        item: Option<&Item>,
        w: &mut Window,
        cx: &mut Context<Desktop>,
    ) -> crate::Result<Self> {
        let v: Value = match item {
            Some(i) => serde_json::from_str(&i.content)?,
            None => json!({"url":"","allowed_tools":[]}),
        };
        let mut input = |hint: &'static str, key: &str| {
            let text = match &v[key] {
                Value::String(s) => s.clone(),
                Value::Array(_) => v[key].to_string(),
                _ => String::new(),
            };
            cx.new(|cx| {
                let mut field = InputState::new(w, cx).placeholder(hint);
                field.set_value(text, w, cx);
                field
            })
        };
        Ok(Self {
            remote: v["url"].is_string(),
            all_tools: v["allowed_tools"].is_null(),
            url: input("https://example.org/mcp", "url"),
            token: input("Optional · MCP_TOKEN", "bearer_token_env"),
            command: input("Absolute path to an executable", "command"),
            arguments: input(r#"["--stdio"]"#, "args"),
            tools: input(r#"["search", "read"]"#, "allowed_tools"),
        })
    }

    pub fn encode(&self, cx: &App) -> crate::Result<String> {
        let mut value = if self.remote {
            let mut server = json!({"url":self.url.read(cx).value().trim()});
            let token = self.token.read(cx).value();
            if !token.trim().is_empty() {
                server["bearer_token_env"] = json!(token.trim());
            }
            server
        } else {
            json!({"command":self.command.read(cx).value().trim(),
                "args":strings(&self.arguments,cx).map_err(|_|"Arguments must be a JSON list of strings.")?})
        };
        if !self.all_tools {
            value["allowed_tools"] = strings(&self.tools, cx)
                .map_err(|_| "Allowed tools must be a JSON list of names.")?;
        }
        Ok(value.to_string())
    }

    pub fn fields(&self, cx: &mut Context<Desktop>) -> Div {
        let mut transport = row().gap_2();
        for (i, (remote, title)) in [(true, "Streamable HTTP"), (false, "Local process")]
            .into_iter()
            .enumerate()
        {
            transport = transport.child(
                Button::new(("server-transport", i))
                    .small()
                    .label(title)
                    .selected(self.remote == remote)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(s) = this
                            .settings_page
                            .draft
                            .as_mut()
                            .and_then(|d| d.server.as_mut())
                        {
                            s.remote = remote;
                            cx.notify()
                        }
                    })),
            );
        }
        let mut form = stack().gap_3().child(field("Transport", transport));
        if self.remote {
            form = form
                .child(field("Server URL", Input::new(&self.url)))
                .child(field(
                    "Bearer token environment variable",
                    Input::new(&self.token),
                ));
        } else {
            form = form
                .child(field("Executable", Input::new(&self.command)))
                .child(field("Arguments · JSON list", Input::new(&self.arguments)));
        }
        form = form.child(
            Switch::new("server-all-tools")
                .checked(self.all_tools)
                .label("Allow all tools on this server")
                .on_click(cx.listener(|this, all: &bool, _, cx| {
                    if let Some(s) = this
                        .settings_page
                        .draft
                        .as_mut()
                        .and_then(|d| d.server.as_mut())
                    {
                        s.all_tools = *all;
                        cx.notify()
                    }
                })),
        );
        if !self.all_tools {
            form = form
                .child(field("Allowed tools · JSON list", Input::new(&self.tools)))
                .child(note("An empty list allows resources only."));
        }
        form
    }
}
