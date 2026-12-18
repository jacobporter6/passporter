//! The rename field under the agent header, drawn by the extras module
//! ([`crate::extras::mount`]): the current name, selected for typing over,
//! Cancel and Save. Its feed is [`super::rename::feed`]; later feeds are
//! not used (the field keeps what the user typed). On a rename the bridge
//! takes, it closes; the new title arrives through the stream.

use leptos::html;
use leptos::prelude::*;
use leptos::task::spawn_local;
use protocol::{AgentId, MAX_SESSION_NAME_CHARS, RenameRequest};
use web_sys::HtmlElement;

use super::rename::{self, Checked};
use crate::extras::Surface;
use crate::extras::mount::{self, Mounted};

/// Draws the field for the agent and title in `feed` in `root`; nothing
/// for a feed it cannot read.
pub fn mount(root: HtmlElement, feed: &str) -> Mounted {
    let field = rename::read_feed(feed);
    Mounted::new(
        root,
        move || {
            field
                .map(|(agent, title)| view! { <Field agent=agent title=title /> })
                .into_any()
        },
        |_| false,
    )
}

#[component]
fn Field(agent: AgentId, title: String) -> impl IntoView {
    let agent = StoredValue::new(agent);
    let current = StoredValue::new(title.clone());
    let name = RwSignal::new(title);
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let input = NodeRef::<html::Input>::new();
    // Ready to type over, the keyboard up.
    input.on_load(|input| {
        let _ = input.focus();
        input.select();
    });
    let close = || mount::close(Surface::Rename);
    let save = move || {
        if busy.get_untracked() {
            return;
        }
        let name = match current.with_value(|current| rename::check(&name.get_untracked(), current))
        {
            Checked::Unchanged => return close(),
            Checked::Invalid(text) => return error.set(Some(text.to_owned())),
            Checked::Send(name) => name,
        };
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            let request = RenameRequest { name };
            let outcome = mount::api().rename(&agent.get_value(), &request).await;
            match rename::answer(outcome) {
                Ok(()) => close(),
                Err(text) => {
                    let _ = error.try_set(Some(text));
                    let _ = busy.try_set(false);
                }
            }
        });
    };
    view! {
        <div
            class="confirm rename-field"
            role="group"
            aria-label="Rename the agent"
        >
            <label class="field-label" for="rename-agent-name">"Name"</label>
            <input
                id="rename-agent-name"
                class="field"
                type="text"
                autocomplete="off"
                enterkeyhint="done"
                maxlength=MAX_SESSION_NAME_CHARS.to_string()
                aria-describedby="rename-agent-error"
                node_ref=input
                disabled=busy
                prop:value=move || name.get()
                on:input=move |ev| name.set(event_target_value(&ev))
                // Enter saves, Escape cancels.
                on:keydown=move |ev: leptos::ev::KeyboardEvent| match ev.key().as_str() {
                    "Enter" => save(),
                    "Escape" => close(),
                    _ => {}
                }
            />
            <p id="rename-agent-error" class="field-error" role="alert">{move || error.get()}</p>
            <div class="confirm-actions">
                <button type="button" class="button button-secondary" on:click=move |_| close()>"Cancel"</button>
                <button type="button" class="button button-primary rename-save" disabled=busy on:click=move |_| save()>"Save"</button>
            </div>
        </div>
    }
}
