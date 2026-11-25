use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use anyhow::{Error, bail};

use pdm_api_types::{PRIV_RESOURCE_MODIFY, SINGLE_LINE_COMMENT_SCHEMA, VIEW_ID_SCHEMA};
use yew::virtual_dom::{Key, VComp, VNode};

use crate::folders::{FolderCatalog, FolderPath, Placement, PlacementField};
use proxmox_yew_comp::percent_encoding::percent_encode_component;
use proxmox_yew_comp::{
    AclContext, EditWindow, SchemaValidation, http_delete, http_get, http_post, http_put,
};
use proxmox_yew_comp::{
    LoadableComponent, LoadableComponentContext, LoadableComponentMaster,
    LoadableComponentScopeExt, LoadableComponentState,
};

use pwt::prelude::*;
use pwt::state::{Selection, Store};
use pwt::widget::data_table::{DataTable, DataTableColumn, DataTableHeader, DataTableMouseEvent};
use pwt::widget::form::{Checkbox, DisplayField, Field, FormContext};
use pwt::widget::{Button, ConfirmDialog, InputPanel, Toolbar, Tooltip};

use pdm_api_types::views::{ViewConfig, ViewLayout, ViewTemplate};

use crate::ViewListContext;
use crate::widget::{ViewFilterSelector, ViewSelector};

async fn create_view(
    base_url: AttrValue,
    store: Store<ViewConfig>,
    form_ctx: FormContext,
) -> Result<(), Error> {
    let mut data = form_ctx.get_submit_data();
    let layout = form_ctx.read().get_field_text("copy-from");
    let layout = match layout.as_str() {
        "" => Some(serde_json::to_string(&ViewTemplate {
            description: String::new(),
            layout: ViewLayout::Rows { rows: Vec::new() },
        })?),
        "__dashboard__" => None,
        layout => {
            let store = store.read();
            if let Some(config) = store.lookup_record(&Key::from(layout)) {
                Some(config.layout.clone())
            } else {
                bail!("Source View not found")
            }
        }
    };

    if let Some(layout) = layout {
        data["layout"] = layout.into();
    }

    http_post(base_url.as_str(), Some(data))
        .await
        .map_err(crate::shown_error)
}

async fn update_view(
    base_url: AttrValue,
    form_ctx: FormContext,
    may_edit_filters: bool,
    source: PlacementField,
) -> Result<(), Error> {
    let data = form_ctx.get_submit_data();
    let id = form_ctx.read().get_field_text("id");
    // deleting filters is changing them, which needs the privilege on /view
    let deletable: &[&str] = if may_edit_filters {
        &["include", "exclude", "include-all", "comment"]
    } else {
        &["comment"]
    };
    let params = source.update(&form_ctx, data, deletable)?;
    let id = percent_encode_component(&id);

    http_put(&format!("{base_url}/{id}"), Some(params))
        .await
        .map_err(crate::shown_error)
}

#[derive(PartialEq, Clone, Properties)]
pub struct ViewGrid {
    #[prop_or("/config/views".into())]
    base_url: AttrValue,
}

impl ViewGrid {
    pub fn new() -> Self {
        yew::props!(Self {})
    }
}

impl Default for ViewGrid {
    fn default() -> Self {
        Self::new()
    }
}

impl From<ViewGrid> for VNode {
    fn from(val: ViewGrid) -> Self {
        VComp::new::<LoadableComponentMaster<ViewGridComp>>(Rc::new(val), None).into()
    }
}

pub enum Msg {
    Catalog(FolderCatalog),
    LoadFinished(Vec<ViewConfig>),
    Remove(Key),
    Reload,
    UpdateAcl(AclContext),
}

#[derive(PartialEq)]
pub enum ViewState {
    Create,
    Edit,
    Remove,
}

#[doc(hidden)]
pub struct ViewGridComp {
    state: LoadableComponentState<ViewState>,
    catalog: FolderCatalog,
    _catalog_listener: ContextHandle<FolderCatalog>,
    store: Store<ViewConfig>,
    columns: Rc<Vec<DataTableHeader<ViewConfig>>>,
    selection: Selection,
    acl_context: AclContext,
    _acl_context_handle: ContextHandle<AclContext>,
}

pwt::impl_deref_mut_property!(ViewGridComp, state, LoadableComponentState<ViewState>);

impl ViewGridComp {
    fn columns() -> Rc<Vec<DataTableHeader<ViewConfig>>> {
        let columns = vec![
            DataTableColumn::new("ID")
                .flex(5)
                .get_property(|value: &ViewConfig| value.id.as_str())
                .sort_order(true)
                .into(),
            DataTableColumn::new(tr!("Source Folder"))
                .flex(3)
                .render(|v: &ViewConfig| html! { <FolderPath path={v.source_folder.clone()} /> })
                .into(),
            DataTableColumn::new(tr!("# Included"))
                .flex(1)
                .sorter(|a: &ViewConfig, b: &ViewConfig| {
                    let a = if a.include_all.unwrap_or_default() {
                        usize::MAX
                    } else {
                        a.include.len()
                    };
                    let b = if b.include_all.unwrap_or_default() {
                        usize::MAX
                    } else {
                        b.include.len()
                    };
                    a.cmp(&b)
                })
                .render(|value: &ViewConfig| {
                    if value.include_all.unwrap_or_default() {
                        tr!("All").into()
                    } else {
                        value.include.len().into()
                    }
                })
                .into(),
            DataTableColumn::new(tr!("# Excluded"))
                .flex(1)
                .get_property_owned(|value: &ViewConfig| value.exclude.len())
                .into(),
            DataTableColumn::new(tr!("Custom Layout"))
                .flex(1)
                .render(|value: &ViewConfig| {
                    if value.layout.is_empty() {
                        tr!("No").into()
                    } else {
                        tr!("Yes").into()
                    }
                })
                .into(),
            DataTableColumn::new(tr!("Comment"))
                .flex(5)
                .render(|value: &ViewConfig| html! { value.comment.clone().unwrap_or_default() })
                .into(),
        ];

        Rc::new(columns)
    }

    fn create_add_dialog(&self, ctx: &LoadableComponentContext<Self>) -> Html {
        let props = ctx.props();
        let store = self.store.clone();
        let source = Placement::ViewSource
            .field(&self.catalog, &self.acl_context)
            .editable(true)
            .large();
        EditWindow::new(tr!("Add") + ": " + &tr!("View"))
            .renderer(move |form_ctx| {
                input_panel(form_ctx, InputPanelMode::Create(store.clone()), &source)
            })
            .on_submit({
                let base_url = props.base_url.clone();
                let store = self.store.clone();
                move |form| create_view(base_url.clone(), store.clone(), form)
            })
            .on_done(ctx.link().clone().callback(|_| Msg::Reload))
            .into()
    }

    fn create_edit_dialog(&self, selection: Key, ctx: &LoadableComponentContext<Self>) -> Html {
        let props = ctx.props();
        let id = selection.to_string();
        let may_edit_filters = self
            .acl_context
            .check_privs(&["view"], PRIV_RESOURCE_MODIFY);
        let source = Placement::ViewSource
            .field(&self.catalog, &self.acl_context)
            .object(&id)
            .editable(may_edit_filters)
            .large();
        let for_load = source.clone();
        let for_submit = source.clone();
        EditWindow::new(tr!("Edit") + ": " + &tr!("View"))
            .renderer(move |form_ctx| {
                let mode = InputPanelMode::Edit {
                    id: id.clone(),
                    may_edit_filters,
                };
                input_panel(form_ctx, mode, &source)
            })
            .on_submit({
                let base_url = props.base_url.clone();
                move |form| {
                    update_view(base_url.clone(), form, may_edit_filters, for_submit.clone())
                }
            })
            .loader((
                move |url| for_load.clone().load(url),
                format!(
                    "{}/{}",
                    props.base_url,
                    percent_encode_component(&selection)
                ),
            ))
            .submit_digest(true)
            .on_done(ctx.link().callback(|_| Msg::Reload))
            .into()
    }
}

impl LoadableComponent for ViewGridComp {
    type Properties = ViewGrid;
    type Message = Msg;
    type ViewState = ViewState;

    fn create(ctx: &proxmox_yew_comp::LoadableComponentContext<Self>) -> Self {
        let selection = Selection::new().on_select({
            let link = ctx.link().clone();
            move |_| link.send_redraw()
        });
        let (acl_context, _acl_context_handle) = ctx
            .link()
            .context(ctx.link().callback(Msg::UpdateAcl))
            .expect("acl context not present");
        let (catalog, _catalog_listener) = ctx
            .link()
            .context(ctx.link().callback(Msg::Catalog))
            .expect("no folder catalog");
        Self {
            state: LoadableComponentState::new(),
            catalog,
            _catalog_listener,
            store: Store::with_extract_key(|config: &ViewConfig| config.id.as_str().into()),
            columns: Self::columns(),
            selection,
            acl_context,
            _acl_context_handle,
        }
    }

    fn update(
        &mut self,
        ctx: &proxmox_yew_comp::LoadableComponentContext<Self>,
        msg: Self::Message,
    ) -> bool {
        match msg {
            Msg::Catalog(catalog) => self.catalog = catalog,
            Msg::LoadFinished(data) => self.store.set_data(data),
            Msg::Remove(key) => {
                if let Some(rec) = self.store.read().lookup_record(&key) {
                    let id = rec.id.clone();
                    let link = ctx.link().clone();
                    let base_url = ctx.props().base_url.clone();
                    ctx.link().spawn(async move {
                        match http_delete(format!("{base_url}/{id}"), None).await {
                            Ok(()) => {}
                            Err(err) => {
                                link.show_error(
                                    tr!("Error"),
                                    tr!(
                                        "Could not delete '{0}': '{1}'",
                                        id,
                                        crate::error_text(&err)
                                    ),
                                    true,
                                );
                            }
                        }
                        link.send_message(Msg::Reload);
                    });
                }
            }
            Msg::Reload => {
                ctx.link().change_view(None);
                ctx.link().send_reload();
                if let Some((context, _)) = ctx
                    .link()
                    .context::<ViewListContext>(Callback::from(|_| {}))
                {
                    context.update_views();
                }
            }
            Msg::UpdateAcl(acl_context) => self.acl_context = acl_context,
        }
        true
    }

    fn toolbar(&self, ctx: &proxmox_yew_comp::LoadableComponentContext<Self>) -> Option<Html> {
        let selection = self.selection.selected_key();
        let link = ctx.link();
        // adding and removing views is checked on /view itself
        let can_modify = self
            .acl_context
            .check_privs(&["view"], PRIV_RESOURCE_MODIFY);
        let can_edit = selection
            .as_ref()
            .is_some_and(|key| may_edit_view(&self.acl_context, key));
        let missing_privilege = || tr!("Requires the {0} privilege", "Resource.Modify");
        let blocked = |allowed: bool| (selection.is_some() && !allowed).then(missing_privilege);
        Some(
            Toolbar::new()
                .border_bottom(true)
                .with_child(
                    Tooltip::new(
                        Button::new(tr!("Add"))
                            .disabled(!can_modify)
                            .on_activate(link.change_view_callback(|_| Some(ViewState::Create))),
                    )
                    .tip((!can_modify).then(missing_privilege)),
                )
                .with_child(
                    Tooltip::new(
                        Button::new(tr!("Edit"))
                            .disabled(!can_edit)
                            .on_activate(link.change_view_callback(move |_| Some(ViewState::Edit))),
                    )
                    .tip(blocked(can_edit)),
                )
                .with_child(
                    Tooltip::new(
                        Button::new(tr!("Remove"))
                            .disabled(selection.is_none() || !can_modify)
                            .on_activate(
                                link.change_view_callback(move |_| Some(ViewState::Remove)),
                            ),
                    )
                    .tip(blocked(can_modify)),
                )
                .into(),
        )
    }

    fn load(
        &self,
        ctx: &proxmox_yew_comp::LoadableComponentContext<Self>,
    ) -> Pin<Box<dyn Future<Output = Result<(), anyhow::Error>>>> {
        let base_url = ctx.props().base_url.clone();
        let link = ctx.link().clone();
        Box::pin(async move {
            let data = http_get(base_url.as_str(), None)
                .await
                .map_err(crate::shown_error)?;
            link.send_message(Msg::LoadFinished(data));
            Ok(())
        })
    }

    fn main_view(&self, ctx: &proxmox_yew_comp::LoadableComponentContext<Self>) -> Html {
        let link = ctx.link().clone();
        let acl_context = self.acl_context.clone();
        DataTable::new(self.columns.clone(), self.store.clone())
            .on_row_dblclick(move |event: &mut DataTableMouseEvent| {
                if may_edit_view(&acl_context, &event.record_key) {
                    link.change_view(Some(ViewState::Edit));
                }
            })
            .selection(self.selection.clone())
            .into()
    }

    fn dialog_view(
        &self,
        ctx: &proxmox_yew_comp::LoadableComponentContext<Self>,
        view_state: &Self::ViewState,
    ) -> Option<Html> {
        match view_state {
            ViewState::Create => Some(self.create_add_dialog(ctx)),
            ViewState::Edit => self
                .selection
                .selected_key()
                .map(|key| self.create_edit_dialog(key, ctx)),
            ViewState::Remove => self.selection.selected_key().map(|key| {
                ConfirmDialog::new(
                    tr!("Confirm"),
                    tr!("Are you sure you want to remove '{0}'?", key.to_string()),
                )
                .on_close(ctx.link().change_view_callback(|_| None))
                .on_confirm({
                    let link = ctx.link().clone();
                    let key = key.clone();
                    move |_| {
                        link.send_message(Msg::Remove(key.clone()));
                    }
                })
                .into()
            }),
        }
    }
}

/// Whether the user may edit the view. Its filters define which resources the view grants access
/// to, so changing them also needs the privilege on /view itself.
fn may_edit_view(acl_context: &AclContext, id: &str) -> bool {
    acl_context.check_privs(&["view", id], PRIV_RESOURCE_MODIFY)
}

enum InputPanelMode {
    Create(Store<ViewConfig>),
    Edit { id: String, may_edit_filters: bool },
}

fn input_panel(form_ctx: &FormContext, mode: InputPanelMode, source: &PlacementField) -> Html {
    let include_all = form_ctx.read().get_field_checked("include-all");
    let is_create = matches!(mode, InputPanelMode::Create(_));
    // disabled fields are not submitted
    let filters_disabled = matches!(
        mode,
        InputPanelMode::Edit {
            may_edit_filters: false,
            ..
        }
    );
    let mut input_panel = InputPanel::new().padding(4);

    match mode {
        InputPanelMode::Create(store) => {
            input_panel.add_field(
                tr!("Name"),
                Field::new()
                    .name("id")
                    .schema(&VIEW_ID_SCHEMA)
                    .required(true),
            );
            input_panel.add_right_field(
                tr!("Copy Layout from"),
                ViewSelector::new(store)
                    .placeholder(tr!("None"))
                    .name("copy-from")
                    .submit(false),
            );
        }
        InputPanelMode::Edit { id, .. } => input_panel.add_field(
            tr!("Name"),
            DisplayField::new().name("id").value(id.clone()),
        ),
    }

    source.add_to(&mut input_panel, form_ctx);
    input_panel
        .with_large_field(
            tr!("Include All"),
            Checkbox::new()
                .name("include-all")
                .default(is_create)
                .disabled(filters_disabled),
        )
        .with_field_and_options(
            pwt::widget::FieldPosition::Large,
            false,
            include_all,
            tr!("Include"),
            ViewFilterSelector::new()
                .name("include")
                .disabled(include_all || filters_disabled),
        )
        .with_large_field(
            tr!("Exclude"),
            ViewFilterSelector::new()
                .name("exclude")
                .disabled(filters_disabled),
        )
        .with_large_field(
            tr!("Comment"),
            Field::new()
                .name("comment")
                .schema(&SINGLE_LINE_COMMENT_SCHEMA),
        )
        .into()
}
