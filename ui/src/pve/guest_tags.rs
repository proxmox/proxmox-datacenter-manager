//! The tags of a guest in its panel header, with a dialog to edit them. When a guest has tags,
//! they sit on a line below the title and tools; without tags, the edit icon sits in the title
//! row. Editing in place, as in Proxmox VE, would need more room than a line of tags.

use std::collections::HashMap;
use std::rc::Rc;

use anyhow::Error;
use serde_json::json;
use yew::virtual_dom::{VComp, VNode};

use pwt::css::{AlignItems, FlexFit, FlexWrap};
use pwt::prelude::*;
use pwt::widget::form::{Field, FormContext};
use pwt::widget::{ActionIcon, Column, Row, TabPanel};

use proxmox_client::ApiResponseData;
use proxmox_yew_comp::{AclContext, ApiLoadCallback, EditWindow};

use pdm_api_types::pve::{PVE_TAG_SCHEMA, split_pve_tags};
use pdm_api_types::{ConfigurationState, PRIV_RESOURCE_MODIFY};

use crate::renderer::render_panel_header;

use super::utils::{TagCount, render_guest_tag, render_guest_tags_limited};
use super::{GuestInfo, GuestType, action_tooltip, config_change_blocked};

/// The number of tags the panel header shows, the others are counted.
const HEADER_TAGS: usize = 5;
/// The width at which a tag in the panel header is cut, about a dozen characters.
const HEADER_TAG_MAX_WIDTH: &str = "calc(12ch + 2 * var(--pwt-spacer-2))";

#[derive(Clone, PartialEq, Properties)]
pub struct GuestTags {
    remote: AttrValue,
    guest: GuestInfo,
    /// The guest as "name (VMID)", for the title of the dialog.
    label: AttrValue,
    tags: Vec<String>,
    /// The config lock of the guest, which blocks changes.
    #[prop_or_default]
    lock: Option<AttrValue>,
    #[prop_or_default]
    title: Option<Html>,
    #[prop_or_default]
    tools: Vec<Html>,
}

impl GuestTags {
    pub fn new(
        remote: impl Into<AttrValue>,
        guest: GuestInfo,
        label: impl Into<AttrValue>,
        tags: Vec<String>,
        lock: Option<String>,
    ) -> Self {
        yew::props!(Self {
            remote: remote.into(),
            guest,
            label: label.into(),
            tags,
            lock: lock.map(AttrValue::from),
        })
    }

    /// Returns `tabs` with a header that shows the tags and edit icon on a line below the title
    /// and tools when the guest has tags, or places the edit icon in the title row when it has
    /// none.
    pub fn render_tab_panel(mut self, mut tabs: TabPanel) -> Html {
        self.title = tabs.title.take();
        self.tools = std::mem::take(&mut tabs.tools);
        Column::new()
            .class(FlexFit)
            .with_child(self)
            .with_child(tabs)
            .into()
    }
}

impl From<GuestTags> for VNode {
    fn from(val: GuestTags) -> Self {
        VComp::new::<PdmGuestTags>(Rc::new(val), None).into()
    }
}

pub enum Msg {
    Open,
    Close,
    Saved(Vec<String>),
    UpdateAcl(AclContext),
}

pub struct PdmGuestTags {
    acl: Option<AclContext>,
    _acl_handle: Option<ContextHandle<AclContext>>,
    editing: bool,
    /// The tags saved last, shown until the resource list catches up.
    saved: Option<Vec<String>>,
}

fn push_unique_tag(tags: &mut Vec<String>, tag: String) {
    // Proxmox VE treats tags case-insensitively by default, keep the first spelling.
    if !tags.iter().any(|known| known.eq_ignore_ascii_case(&tag)) {
        tags.push(tag);
    }
}

/// Validates every token in a separated tag list against `PVE_TAG_SCHEMA`. Empty input is valid
/// and deletes all tags.
fn validate_tag_list(input: &str) -> Result<(), Error> {
    parse_tags(input).map(|_| ())
}

/// Splits, validates, and deduplicates a separated tag list case-insensitively.
fn parse_tags(input: &str) -> Result<Vec<String>, Error> {
    let mut tags = Vec::new();
    for tag in split_pve_tags(input) {
        PVE_TAG_SCHEMA.parse_simple_value(&tag).map_err(|_| {
            anyhow::Error::msg(tr!(
                "Invalid tag '{0}': tags must start with a letter, digit, or '_' and may only contain letters, digits, '_', '-', '+', and '.'.",
                tag
            ))
        })?;
        push_unique_tag(&mut tags, tag);
    }
    Ok(tags)
}

/// Splits and deduplicates the valid tokens of `input` for the live chip preview.
fn preview_tags(input: &str) -> Vec<String> {
    let mut tags = Vec::new();
    for tag in split_pve_tags(input) {
        if PVE_TAG_SCHEMA.parse_simple_value(&tag).is_ok() {
            push_unique_tag(&mut tags, tag);
        }
    }
    tags
}

/// The tags of the guest as stored in its configuration, with the digest of the configuration.
async fn stored_tags(
    remote: &str,
    guest: GuestInfo,
) -> Result<(Vec<String>, Option<String>), Error> {
    let config = guest.config(remote, ConfigurationState::Active).await?;
    let tags = split_pve_tags(config["tags"].as_str().unwrap_or_default());
    Ok((tags, config["digest"].as_str().map(String::from)))
}

impl PdmGuestTags {
    fn view_editor(&self, ctx: &Context<Self>) -> Html {
        let props = ctx.props();
        let link = ctx.link();

        let title = match props.guest.guest_type {
            GuestType::Qemu => tr!("Edit Tags of VM '{0}'", props.label),
            GuestType::Lxc => tr!("Edit Tags of CT '{0}'", props.label),
        };

        let remote = props.remote.to_string();
        let guest = props.guest;
        let loader = ApiLoadCallback::new({
            let remote = remote.clone();
            move || {
                let remote = remote.clone();
                async move {
                    let (tags, digest) = stored_tags(&remote, guest)
                        .await
                        .map_err(crate::shown_error)?;
                    let attribs = digest
                        .map(|digest| HashMap::from([("digest".to_string(), digest.into())]))
                        .unwrap_or_default();
                    Ok(ApiResponseData {
                        data: json!({ "tags": tags.join("; ") }),
                        attribs,
                    })
                }
            }
        });

        let on_saved = link.callback(Msg::Saved);
        EditWindow::new(title)
            .min_width(400)
            .loader(loader)
            .renderer(move |form_ctx: &FormContext| {
                let raw = form_ctx.read().get_field_text("tags");
                let chips: Vec<Html> = preview_tags(&raw)
                    .into_iter()
                    .map(|tag| render_guest_tag(&tag).into())
                    .collect();
                let label_id = pwt::widget::get_unique_element_id();

                Column::new()
                    .padding(4)
                    .gap(4)
                    .with_optional_child((!chips.is_empty()).then(|| {
                        Row::new()
                            .class("pve-tags")
                            .class(FlexWrap::Wrap)
                            .gap(2)
                            .children(chips)
                    }))
                    .with_child(
                        Column::new()
                            .gap(1)
                            .with_child(
                                html! { <label id={label_id.clone()}>{tr!("Tags")}</label> },
                            )
                            .with_child(
                                Field::new()
                                    .name("tags")
                                    .label_id(label_id)
                                    .placeholder(tr!("Semicolon-, comma-, or space-separated tags"))
                                    .autofocus(true)
                                    .validate(|value: &String| validate_tag_list(value)),
                            ),
                    )
                    .into()
            })
            .on_submit(move |form_ctx: FormContext| {
                let remote = remote.clone();
                let on_saved = on_saved.clone();
                async move {
                    let data = form_ctx.get_submit_data();
                    let tags = parse_tags(data["tags"].as_str().unwrap_or_default())?;
                    let mut update = if tags.is_empty() {
                        json!({ "delete": ["tags"] })
                    } else {
                        json!({ "tags": &tags })
                    };
                    if let Some(digest) = data["digest"].as_str() {
                        update["digest"] = digest.into();
                    }
                    guest
                        .update_config(&remote, update)
                        .await
                        .map_err(crate::shown_error)?;
                    let stored = stored_tags(&remote, guest)
                        .await
                        .map_or(tags, |(stored, _)| stored);
                    on_saved.emit(stored);
                    Ok(())
                }
            })
            .on_done(link.callback(|_| Msg::Close))
            .into()
    }
}

impl Component for PdmGuestTags {
    type Message = Msg;
    type Properties = GuestTags;

    fn create(ctx: &Context<Self>) -> Self {
        let (acl, acl_handle) = ctx
            .link()
            .context(ctx.link().callback(Msg::UpdateAcl))
            .unzip();
        Self {
            acl,
            _acl_handle: acl_handle,
            editing: false,
            saved: None,
        }
    }

    fn update(&mut self, _ctx: &Context<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::Open => self.editing = true,
            Msg::Close => self.editing = false,
            Msg::Saved(tags) => self.saved = Some(tags),
            Msg::UpdateAcl(acl) => self.acl = Some(acl),
        }
        true
    }

    fn changed(&mut self, ctx: &Context<Self>, old_props: &Self::Properties) -> bool {
        if ctx.props().tags != old_props.tags {
            self.saved = None;
        }
        true
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        let props = ctx.props();
        let link = ctx.link();

        let editor = self.editing.then(|| self.view_editor(ctx));

        // Proxmox VE checks its tag rules against the API token of the remote, so tag changes are
        // left to users who may change the whole remote.
        let may_change = self
            .acl
            .as_ref()
            .is_some_and(|acl| acl.check_privs(&["resource", &props.remote], PRIV_RESOURCE_MODIFY));
        let blocked = if may_change {
            // like any change of the configuration, it also needs the privilege on the guest
            config_change_blocked(
                self.acl.as_ref(),
                &props.remote,
                props.guest.vmid,
                props.lock.as_deref(),
            )
        } else {
            Some(tr!(
                "Changing tags requires the Resource.Modify privilege on remote '{0}'",
                props.remote
            ))
        };
        let edit = action_tooltip(
            ActionIcon::new("fa fa-pencil")
                .disabled(blocked.is_some())
                .on_activate(link.callback(|_| Msg::Open)),
            tr!("Edit Tags"),
            blocked,
        );
        let tags = self.saved.as_ref().unwrap_or(&props.tags);
        let (title_action, line) = if tags.is_empty() {
            (Some(edit.into()), None)
        } else {
            let line = Row::new()
                .gap(2)
                .class(AlignItems::Center)
                .min_width(0)
                .with_child(render_guest_tags_limited(
                    tags,
                    HEADER_TAGS,
                    HEADER_TAG_MAX_WIDTH,
                    TagCount::Chip,
                ))
                .with_child(edit);
            (None, Some(line.into()))
        };
        let header =
            render_panel_header(props.title.clone(), title_action, props.tools.clone(), line);

        html! {<>{header}{editor}</>}
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_tags, preview_tags, validate_tag_list};

    #[test]
    fn parses_validates_and_deduplicates_tags() {
        assert!(validate_tag_list("").is_ok());
        assert_eq!(parse_tags("").unwrap(), Vec::<String>::new());

        let parsed = parse_tags("Web; prod, WEB db;;Prod").unwrap();
        assert_eq!(parsed, vec!["Web", "prod", "db"]);
        assert!(validate_tag_list("Web; prod, db").is_ok());

        let err = validate_tag_list("ok -invalid").unwrap_err().to_string();
        assert!(err.contains("-invalid"), "{err}");
        assert!(err.contains("'_', '-', '+', and '.'"), "{err}");
        assert!(!err.contains("regex"), "{err}");
        assert!(parse_tags("ok; -bad").is_err());
        assert_eq!(
            preview_tags("First, -bad; second first"),
            vec!["First", "second"]
        );
    }
}
