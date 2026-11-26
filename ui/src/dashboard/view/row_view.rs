use std::collections::HashSet;
use std::rc::Rc;

use gloo_timers::callback::Timeout;
use pdm_api_types::resource::GuestType;
use wasm_bindgen::JsCast;
use web_sys::Element;
use yew::html::{IntoEventCallback, IntoPropValue};
use yew::virtual_dom::{VComp, VNode};

use pwt::css;
use pwt::prelude::*;
use pwt::props::RenderFn;
use pwt::state::{SharedState, SharedStateObserver};
use pwt::widget::menu::{Menu, MenuButton, MenuItem};
use pwt::widget::{ActionIcon, Button, Column, Container, Row, Tooltip};
use pwt_macros::builder;

use crate::dashboard::view::EditingMessage;
use crate::dashboard::view::row_element::RowElement;
use crate::dashboard::view::widget_options::WidgetOptions;

use pdm_api_types::remotes::RemoteType;
use pdm_api_types::views::{
    LeaderboardType, NodeResourceType, RowWidget, TaskSummaryGrouping, ViewLayout, WidgetType,
};

#[derive(Properties, PartialEq)]
#[builder]
pub struct RowView {
    rows: Vec<Vec<RowWidget>>,
    widget_renderer: RenderFn<RowWidget>,

    #[prop_or_default]
    #[builder(IntoPropValue, into_prop_value)]
    /// If set, enables/disables editing mode
    editing_state: Option<SharedState<Vec<EditingMessage>>>,

    #[prop_or_default]
    #[builder_cb(IntoEventCallback, into_event_callback, ViewLayout)]
    /// Will be called if there is an [`EditingController`] and the editing
    /// is finished.
    on_update_layout: Option<Callback<ViewLayout>>,
}

impl RowView {
    /// Creates a new RowView
    pub fn new(rows: Vec<Vec<RowWidget>>, widget_renderer: impl Into<RenderFn<RowWidget>>) -> Self {
        let widget_renderer = widget_renderer.into();
        yew::props! { Self {rows, widget_renderer }}
    }
}

impl From<RowView> for VNode {
    fn from(val: RowView) -> Self {
        let comp = VComp::new::<RowViewComp>(Rc::new(val), None);
        VNode::from(comp)
    }
}

pub enum OverEvent {
    Pointer(PointerEvent),
    Drag(DragEvent),
}

pub enum DragMsg {
    Start(Position),
    End,
    DragOver(OverEvent, Position),
    Enter(Position),
}

pub enum MoveDirection {
    Up,
    Down,
}
pub enum Msg {
    DragEvent(DragMsg),
    AddRow,
    RemoveRow(usize), // idx
    EditFlex(Position, u32),
    AddWidget(Position, WidgetType),
    RemoveWidget(Position),
    MoveRow(usize, MoveDirection), // idx
    EditWidget(Position),          // key
    CloseWidgetOptions,
    UpdateWidget(Position, RowWidget), // key
    HandleEditMessages,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
/// Represents the position of a widget in a row view
pub struct Position {
    row: usize,
    item: usize,
}

pub struct RowViewComp {
    current_layout: Vec<Vec<(Position, RowWidget)>>,
    new_layout: Option<Vec<Vec<(Position, RowWidget)>>>,
    dragging: Option<Position>,        // index of item
    dragging_target: Option<Position>, // index of item
    drag_timeout: Option<Timeout>,

    edited_widget: Option<Position>, // key of the widget whose options are shown
    edited_titles: HashSet<Position>,

    node_ref: NodeRef,
    edit_mode: bool,
    _editing_observer: Option<SharedStateObserver<Vec<EditingMessage>>>,
}

fn extract_row_layout(rows: &Vec<Vec<RowWidget>>) -> Vec<Vec<(Position, RowWidget)>> {
    rows.iter()
        .enumerate()
        .map(|(row_idx, row)| {
            row.iter()
                .enumerate()
                .map(|(item_idx, item)| {
                    (
                        Position {
                            row: row_idx,
                            item: item_idx,
                        },
                        item.clone(),
                    )
                })
                .collect()
        })
        .collect()
}

/// Returns a position for a new widget in `row` that no other widget uses.
///
/// Positions serve as the widgets' keys and stay with a widget when it is moved, so the current
/// length of the row may already be in use.
fn new_widget_position(layout: &[Vec<(Position, RowWidget)>], row: usize) -> Position {
    let item = layout
        .iter()
        .flatten()
        .filter(|(position, _)| position.row == row)
        .map(|(position, _)| position.item + 1)
        .max()
        .unwrap_or(0);
    Position { row, item }
}

fn move_widget(
    layout: &[Vec<(Position, RowWidget)>],
    source: Position,
    target: Position,
) -> Vec<Vec<(Position, RowWidget)>> {
    let mut new_layout = layout.to_vec();
    let item = new_layout[source.row].remove(source.item);
    let target_idx = new_layout[target.row].len().min(target.item);
    new_layout[target.row].insert(target_idx, item);
    new_layout
}

fn add_widget(
    layout: &mut [Vec<(Position, RowWidget)>],
    coords: Position,
    widget_type: WidgetType,
) -> Position {
    let position = new_widget_position(layout, coords.row);
    layout[coords.row].insert(
        coords.item,
        (
            position,
            RowWidget {
                flex: None,
                title: None,
                r#type: widget_type,
            },
        ),
    );
    position
}

fn update_widget_by_key(
    layout: &mut [Vec<(Position, RowWidget)>],
    edited_titles: &mut HashSet<Position>,
    key: Position,
    widget: RowWidget,
) {
    if let Some((_, item)) = layout
        .iter_mut()
        .flatten()
        .find(|(position, _)| *position == key)
    {
        if item.title != widget.title {
            edited_titles.insert(key);
        }
        *item = widget;
    }
}

fn finish_layout(
    layout: &[Vec<(Position, RowWidget)>],
    edited_titles: &HashSet<Position>,
) -> Vec<Vec<RowWidget>> {
    layout
        .iter()
        .map(|row| {
            row.iter()
                .map(|(key, item)| {
                    if !edited_titles.contains(key) {
                        return item.clone();
                    }
                    let title = item
                        .title
                        .as_deref()
                        .map(str::trim)
                        .filter(|title| !title.is_empty())
                        .map(str::to_string);
                    RowWidget {
                        title,
                        ..item.clone()
                    }
                })
                .collect()
        })
        .collect()
}

impl Component for RowViewComp {
    type Message = Msg;
    type Properties = RowView;

    fn create(ctx: &Context<Self>) -> Self {
        let current_layout = extract_row_layout(&ctx.props().rows);

        let _editing_observer = ctx
            .props()
            .editing_state
            .as_ref()
            .map(|state| state.add_listener(ctx.link().callback(|_| Msg::HandleEditMessages)));

        Self {
            new_layout: None,
            current_layout,
            dragging: None,
            dragging_target: None,
            drag_timeout: None,
            edited_widget: None,
            edited_titles: HashSet::new(),
            node_ref: NodeRef::default(),
            edit_mode: false,
            _editing_observer,
        }
    }

    fn update(&mut self, ctx: &Context<Self>, msg: Self::Message) -> bool {
        match msg {
            Msg::RemoveRow(idx) => {
                let row = self.current_layout.remove(idx);
                for (key, _) in &row {
                    self.edited_titles.remove(key);
                    if self.edited_widget == Some(*key) {
                        self.edited_widget = None;
                    }
                }
            }
            Msg::AddRow => {
                self.current_layout.push(Vec::new());
            }
            Msg::DragEvent(drag_msg) => match drag_msg {
                DragMsg::Start(coords) => {
                    self.dragging = Some(coords);
                    self.dragging_target = Some(coords);
                }
                DragMsg::End => {
                    self.dragging = None;
                    self.dragging_target = None;
                    if let Some(layout) = self.new_layout.take() {
                        self.current_layout = layout;
                    }
                }
                DragMsg::DragOver(event, position) => {
                    // check if the pointer is at a position where the item can be dropped
                    // without flickering, namely where it fits from it's dimensions
                    let (target, pointer_pos) = match event {
                        OverEvent::Pointer(event) => (
                            event.target().and_then(|t| t.dyn_into::<Element>().ok()),
                            (event.client_x(), event.client_y()),
                        ),
                        OverEvent::Drag(event) => (
                            event.target().and_then(|t| t.dyn_into::<Element>().ok()),
                            (event.client_x(), event.client_y()),
                        ),
                    };
                    if let Some(el) = self.node_ref.cast::<Element>() {
                        if let Ok(Some(dragging_el)) = el.query_selector(".dragging-item") {
                            let dragging_rect = dragging_el.get_bounding_client_rect();

                            if let Some(target) = target {
                                let target_rect = target.get_bounding_client_rect();

                                let x = pointer_pos.0 as f64;
                                let x_min = target_rect.x();
                                let x_max = target_rect.x() + dragging_rect.width();

                                let y = pointer_pos.1 as f64;
                                let y_min = target_rect.y();
                                let y_max = target_rect.y() + dragging_rect.height();

                                if x >= x_min && x <= x_max && y >= y_min && y <= y_max {
                                    ctx.link()
                                        .send_message(Msg::DragEvent(DragMsg::Enter(position)));
                                }
                            }
                        }
                    }
                }
                DragMsg::Enter(coords) => {
                    if let Some(source_coords) = self.dragging {
                        self.new_layout =
                            Some(move_widget(&self.current_layout, source_coords, coords));
                    }
                    self.dragging_target = Some(coords);
                }
            },
            Msg::EditFlex(coords, flex) => {
                self.current_layout[coords.row][coords.item].1.flex = Some(flex.max(1) as f32);
            }
            Msg::AddWidget(coords, widget_type) => {
                add_widget(&mut self.current_layout, coords, widget_type);
            }
            Msg::RemoveWidget(coords) => {
                let (key, _) = self.current_layout[coords.row].remove(coords.item);
                self.edited_titles.remove(&key);
                if self.edited_widget == Some(key) {
                    self.edited_widget = None;
                }
            }
            Msg::MoveRow(old, direction) => {
                let mut new_layout = self.current_layout.clone();
                let row = new_layout.remove(old);
                let new_idx = match direction {
                    MoveDirection::Up => old.saturating_sub(1),
                    MoveDirection::Down => old.saturating_add(1).min(new_layout.len()),
                };
                new_layout.insert(new_idx, row);
                self.current_layout = new_layout;
            }
            Msg::EditWidget(key) => {
                self.edited_widget = match self.edited_widget {
                    Some(current) if current == key => None,
                    _ => Some(key),
                };
            }
            Msg::CloseWidgetOptions => {
                self.edited_widget = None;
            }
            Msg::UpdateWidget(key, widget) => {
                update_widget_by_key(
                    &mut self.current_layout,
                    &mut self.edited_titles,
                    key,
                    widget,
                );
            }
            Msg::HandleEditMessages => {
                let props = ctx.props();
                let state = match props.editing_state.clone() {
                    Some(state) => state,
                    None => return false,
                };

                if state.read().len() == 0 {
                    return false;
                } // Note: avoid endless loop

                let list = state.write().split_off(0);
                let mut editing = self.edit_mode;
                let mut trigger_finish = false;
                let mut cancel = false;
                for msg in list {
                    match msg {
                        EditingMessage::Start => editing = true,
                        EditingMessage::Cancel => {
                            if editing {
                                cancel = true;
                            }
                            editing = false;
                        }
                        EditingMessage::Finish => {
                            if editing {
                                trigger_finish = true;
                            }
                            editing = false;
                        }
                    }
                }
                if let (true, Some(on_update_layout)) = (trigger_finish, &props.on_update_layout) {
                    let rows = finish_layout(&self.current_layout, &self.edited_titles);
                    on_update_layout.emit(ViewLayout::Rows { rows });
                }
                if cancel {
                    self.current_layout = extract_row_layout(&props.rows);
                }
                self.edit_mode = editing;
                if !self.edit_mode {
                    self.dragging = None;
                    self.dragging_target = None;
                    self.drag_timeout = None;
                    self.edited_widget = None;
                    self.edited_titles.clear();
                }
            }
        }
        true
    }

    fn changed(&mut self, ctx: &Context<Self>, old_props: &Self::Properties) -> bool {
        let props = ctx.props();
        if props.editing_state != old_props.editing_state {
            self._editing_observer = props
                .editing_state
                .as_ref()
                .map(|state| state.add_listener(ctx.link().callback(|_| Msg::HandleEditMessages)));
            // editing is no longer allowed, drop changes that could not be saved anyway, also
            // finished ones whose save is still pending
            if props.editing_state.is_none() {
                self.edit_mode = false;
                self.new_layout = None;
                self.dragging = None;
                self.dragging_target = None;
                self.drag_timeout = None;
                self.edited_widget = None;
                self.edited_titles.clear();
                self.current_layout = extract_row_layout(&props.rows);
            }
        }
        if props.rows != old_props.rows {
            let new_layout = extract_row_layout(&props.rows);
            if new_layout != self.current_layout {
                self.current_layout = new_layout;
                self.edited_widget = None;
                self.edited_titles.clear();
            }
        }

        true
    }

    fn view(&self, ctx: &Context<Self>) -> Html {
        let props = ctx.props();
        let mut view = Column::new().onpointerup(
            (self.dragging.is_some() && self.edit_mode)
                .then_some(ctx.link().callback(|_| Msg::DragEvent(DragMsg::End))),
        );
        let layout = self.new_layout.as_ref().unwrap_or(&self.current_layout);
        let mut row = Row::new()
            .padding_x(2)
            .class(css::FlexDirection::Row)
            .class(css::FlexWrap::Wrap);

        if layout.iter().flatten().count() == 0 && !self.edit_mode {
            let message = if props.editing_state.is_some() {
                let icon = "<i class=\"fa fa-pencil\"></i>";
                let message = tr!(
                    "The layout is empty. To add widgets, enable editing by clicking the {0} icon above.",
                    icon
                );
                Html::from_html_unchecked(message.into())
            } else {
                tr!("The layout is empty.").into()
            };
            row.add_child(
                Container::new()
                    .flex(1.0)
                    .padding(4)
                    .class(css::TextAlign::Center)
                    .with_child(message),
            );
        }
        for (row_idx, items) in layout.iter().enumerate() {
            let flex_sum: f32 = items
                .iter()
                .map(|(_, item)| 1.0f32.max(item.flex.unwrap_or(1.0)))
                .sum();
            let gaps_ratio = 1.0; //items.len().saturating_sub(1) as f32 / items.len() as f32;

            for (item_idx, (coords, item)) in items.iter().enumerate() {
                let flex = 1.0f32.max(item.flex.unwrap_or(1.0));
                let flex_ratio = 95.0 * flex / flex_sum;
                // we have to subtract the gaps too
                let flex_style = format!(
                    "{} {} calc({}% - calc({} * var(--pwt-spacer-4)))",
                    flex, flex, flex_ratio, gaps_ratio
                );
                let current_coords = Position {
                    row: row_idx,
                    item: item_idx,
                };

                let row_element = RowElement::new(item.clone(), props.widget_renderer.clone())
                    .margin_x(2)
                    .margin_bottom(4)
                    .edit_mode(self.edit_mode)
                    .is_dragging(self.dragging_target == Some(current_coords))
                    .selected(self.edit_mode && self.edited_widget == Some(*coords))
                    .key(format!("item-{}-{}", coords.row, coords.item))
                    .style("flex", flex_style)
                    .style("touch-action", self.edit_mode.then_some("none"))
                    .on_remove(
                        ctx.link()
                            .callback(move |_| Msg::RemoveWidget(current_coords)),
                    )
                    .on_flex_change(
                        ctx.link()
                            .callback(move |flex| Msg::EditFlex(current_coords, flex)),
                    )
                    .on_edit({
                        let key = *coords;
                        ctx.link().callback(move |_| Msg::EditWidget(key))
                    })
                    .ondragstart(ctx.link().callback(move |event: DragEvent| {
                        let data = event.data_transfer().unwrap();
                        let _ = data.clear_data();
                        let _ = data.set_data("", "");
                        Msg::DragEvent(DragMsg::Start(current_coords))
                    }))
                    .onpointerdown(self.edit_mode.then_some(ctx.link().callback(
                        move |event: PointerEvent| {
                            // we need to release the pointer capture to trigger pointer events
                            // on other elements
                            if let Some(target) = event
                                .target()
                                .and_then(|target| target.dyn_into::<Element>().ok())
                            {
                                let _ = target.release_pointer_capture(event.pointer_id());
                            }
                            Msg::DragEvent(DragMsg::Start(current_coords))
                        },
                    )))
                    .ondragend(ctx.link().callback(|_| Msg::DragEvent(DragMsg::End)))
                    .onpointermove((self.dragging.is_some() && self.edit_mode).then_some(
                        ctx.link().callback(move |event: PointerEvent| {
                            Msg::DragEvent(DragMsg::DragOver(
                                OverEvent::Pointer(event),
                                current_coords,
                            ))
                        }),
                    ))
                    .ondragover((self.dragging.is_some() && self.edit_mode).then_some(
                        ctx.link().callback(move |event: DragEvent| {
                            Msg::DragEvent(DragMsg::DragOver(
                                OverEvent::Drag(event),
                                current_coords,
                            ))
                        }),
                    ))
                    .ondragover(|event: DragEvent| event.prevent_default())
                    .ondrop(ctx.link().callback(|event: DragEvent| {
                        event.prevent_default();
                        Msg::DragEvent(DragMsg::End)
                    }));

                row.add_child(row_element);
            }

            if self.edit_mode {
                let drop_coords = Position {
                    row: row_idx,
                    item: items.len().saturating_sub(1),
                };
                let is_first_row = row_idx == 0;
                let is_last_row = row_idx == (layout.len().saturating_sub(1));
                row.add_child(
                    Container::new()
                        .key(format!("row-add-{}", row_idx))
                        .style("flex", "1 1 100%")
                        .margin_x(2)
                        .margin_bottom(4)
                        .padding_bottom(4)
                        .border_bottom(true)
                        .ondragenter(
                            ctx.link()
                                .callback(move |_| Msg::DragEvent(DragMsg::Enter(drop_coords))),
                        )
                        .onpointerenter(
                            (self.dragging.is_some() && self.edit_mode)
                                .then_some(ctx.link().callback(move |_| {
                                    Msg::DragEvent(DragMsg::Enter(drop_coords))
                                })),
                        )
                        // necessary for drop event to trigger
                        .ondragover(|event: DragEvent| event.prevent_default())
                        .ondrop(ctx.link().callback(|event: DragEvent| {
                            event.prevent_default();
                            Msg::DragEvent(DragMsg::End)
                        }))
                        .with_child(
                            Row::new()
                                .gap(2)
                                .with_child(
                                    MenuButton::new(tr!("Add Widget"))
                                        .class(css::ColorScheme::Primary)
                                        .show_arrow(true)
                                        .icon_class("fa fa-plus-circle")
                                        .menu(create_menu(
                                            ctx,
                                            Position {
                                                row: row_idx,
                                                item: items.len(),
                                            },
                                        )),
                                )
                                .with_child(
                                    Button::new(tr!("Remove Row"))
                                        .icon_class("fa fa-times")
                                        .class(css::ColorScheme::Error)
                                        .on_activate(
                                            ctx.link().callback(move |_| Msg::RemoveRow(row_idx)),
                                        ),
                                )
                                .with_flex_spacer()
                                .with_child(
                                    Tooltip::new(
                                        ActionIcon::new("fa fa-arrow-down")
                                            .on_activate(ctx.link().callback(move |_| {
                                                Msg::MoveRow(row_idx, MoveDirection::Down)
                                            }))
                                            .disabled(is_last_row),
                                    )
                                    .tip(tr!("Move Row down")),
                                )
                                .with_child(
                                    Tooltip::new(
                                        ActionIcon::new("fa fa-arrow-up")
                                            .on_activate(ctx.link().callback(move |_| {
                                                Msg::MoveRow(row_idx, MoveDirection::Up)
                                            }))
                                            .disabled(is_first_row),
                                    )
                                    .tip(tr!("Move Row up")),
                                ),
                        ),
                );
            }
            row.add_child(
                Container::new()
                    .key(format!("spacer-{row_idx}"))
                    .style("flex", "1 1 100%"),
            );
        }
        if self.edit_mode {
            row.add_child(
                Container::new()
                    .key("add-row")
                    .padding_x(2)
                    .style("flex", "1 1 100%")
                    .with_child(
                        Button::new(tr!("Add Row"))
                            .class(css::ColorScheme::Secondary)
                            .icon_class("fa fa-plus-circle")
                            .on_activate(ctx.link().callback(|_| Msg::AddRow)),
                    ),
            );
        }
        let widget_options = self
            .edited_widget
            .filter(|_| self.edit_mode)
            .and_then(|key| {
                layout
                    .iter()
                    .flatten()
                    .find(|(position, _)| *position == key)
            })
            .map(|(key, widget)| {
                let key = *key;
                Container::new()
                    .key(format!("options-{}-{}", key.row, key.item))
                    .margin_end(4)
                    .margin_bottom(4)
                    .style("flex", "0 0 auto")
                    .style("width", "400px")
                    .style("max-width", "40%")
                    // keep the options visible while scrolling through long layouts
                    .style("position", "sticky")
                    .style("top", "0")
                    .with_child(
                        WidgetOptions::new(widget.clone())
                            .on_change(
                                ctx.link()
                                    .callback(move |widget| Msg::UpdateWidget(key, widget)),
                            )
                            .on_close(ctx.link().callback(|_| Msg::CloseWidgetOptions)),
                    )
            });

        view.add_child(
            Row::new()
                .class(css::AlignItems::Start)
                .class("pwt-content-spacer-colors")
                .with_child(
                    row.key("rows")
                        .class(css::Flex::Fill)
                        .style("min-width", "0"),
                )
                .with_optional_child(widget_options),
        );
        view.into_html_with_ref(self.node_ref.clone())
    }
}

fn create_menu(ctx: &yew::Context<RowViewComp>, new_coords: Position) -> Menu {
    let create_callback = |widget: WidgetType| {
        ctx.link()
            .callback(move |_| Msg::AddWidget(new_coords, widget.clone()))
    };
    let create_gauge_menu = |remote_type: Option<RemoteType>| -> Menu {
        Menu::new()
            .with_item(
                MenuItem::new(tr!("All Resources")).on_select(create_callback(
                    WidgetType::NodeResourceGauge {
                        resource: None,
                        remote_type,
                    },
                )),
            )
            .with_item(MenuItem::new(tr!("CPU")).on_select(create_callback(
                WidgetType::NodeResourceGauge {
                    resource: Some(NodeResourceType::Cpu),
                    remote_type,
                },
            )))
            .with_item(MenuItem::new(tr!("Memory")).on_select(create_callback(
                WidgetType::NodeResourceGauge {
                    resource: Some(NodeResourceType::Memory),
                    remote_type,
                },
            )))
            .with_item(MenuItem::new(tr!("Storage")).on_select(create_callback(
                WidgetType::NodeResourceGauge {
                    resource: Some(NodeResourceType::Storage),
                    remote_type,
                },
            )))
    };
    Menu::new()
        .with_item(
            MenuItem::new(tr!("Remote Panel"))
                .on_select(create_callback(WidgetType::Remotes { show_wizard: true })),
        )
        .with_item(
            MenuItem::new(tr!("Node Panels")).menu(
                Menu::new()
                    .with_item(
                        MenuItem::new(tr!("All Nodes"))
                            .on_select(create_callback(WidgetType::Nodes { remote_type: None })),
                    )
                    .with_item(MenuItem::new(tr!("PBS Nodes")).on_select(create_callback(
                        WidgetType::Nodes {
                            remote_type: Some(RemoteType::Pbs),
                        },
                    )))
                    .with_item(MenuItem::new(tr!("PVE Nodes")).on_select(create_callback(
                        WidgetType::Nodes {
                            remote_type: Some(RemoteType::Pve),
                        },
                    ))),
            ),
        )
        .with_item(
            MenuItem::new(tr!("Guest Panels")).menu(
                Menu::new()
                    .with_item(
                        MenuItem::new(tr!("All Guests"))
                            .on_select(create_callback(WidgetType::Guests { guest_type: None })),
                    )
                    .with_item(
                        MenuItem::new(tr!("Virtual Machines")).on_select(create_callback(
                            WidgetType::Guests {
                                guest_type: Some(GuestType::Qemu),
                            },
                        )),
                    )
                    .with_item(
                        MenuItem::new(tr!("Linux Containers")).on_select(create_callback(
                            WidgetType::Guests {
                                guest_type: Some(GuestType::Lxc),
                            },
                        )),
                    ),
            ),
        )
        .with_item(
            MenuItem::new(tr!("Subscription Panel"))
                .on_select(create_callback(WidgetType::Subscription)),
        )
        .with_item(
            MenuItem::new(tr!("Updates Panel")).on_select(create_callback(WidgetType::Updates)),
        )
        .with_item(
            MenuItem::new(tr!("PBS Datastores"))
                .on_select(create_callback(WidgetType::PbsDatastores)),
        )
        .with_item(
            MenuItem::new(tr!("Leaderboards")).menu(
                Menu::new()
                    .with_item(
                        MenuItem::new(tr!("Guests with Highest CPU Usage")).on_select(
                            create_callback(WidgetType::Leaderboard {
                                leaderboard_type: LeaderboardType::GuestCpu,
                            }),
                        ),
                    )
                    .with_item(
                        MenuItem::new(tr!("Guests with Highest Memory Usage")).on_select(
                            create_callback(WidgetType::Leaderboard {
                                leaderboard_type: LeaderboardType::GuestMemory,
                            }),
                        ),
                    )
                    .with_item(
                        MenuItem::new(tr!("Nodes with Highest CPU Usage")).on_select(
                            create_callback(WidgetType::Leaderboard {
                                leaderboard_type: LeaderboardType::NodeCpu,
                            }),
                        ),
                    )
                    .with_item(
                        MenuItem::new(tr!("Nodes with Highest Memory Usage")).on_select(
                            create_callback(WidgetType::Leaderboard {
                                leaderboard_type: LeaderboardType::NodeMemory,
                            }),
                        ),
                    )
                    .with_item(MenuItem::new(tr!("Storages with Highest Usage")).on_select(
                        create_callback(WidgetType::Leaderboard {
                            leaderboard_type: LeaderboardType::StorageUsage,
                        }),
                    )),
            ),
        )
        .with_item(
            MenuItem::new(tr!("Task Summaries")).menu(
                Menu::new()
                    .with_item(MenuItem::new(tr!("Task Summary by Category")).on_select(
                        create_callback(WidgetType::TaskSummary {
                            grouping: TaskSummaryGrouping::Category,
                        }),
                    ))
                    .with_item(
                        MenuItem::new(tr!("Task Summary Sorted by Failed Tasks")).on_select(
                            create_callback(WidgetType::TaskSummary {
                                grouping: TaskSummaryGrouping::Remote,
                            }),
                        ),
                    ),
            ),
        )
        .with_item(MenuItem::new(tr!("SDN Panel")).on_select(create_callback(WidgetType::Sdn)))
        .with_item(MenuItem::new(tr!("Ceph Panel")).on_select(create_callback(WidgetType::Ceph)))
        .with_item(MenuItem::new(tr!("Map")).on_select(create_callback(WidgetType::Map)))
        .with_item(
            MenuItem::new(tr!("Resource Tree"))
                .on_select(create_callback(WidgetType::ResourceTree)),
        )
        .with_item(
            MenuItem::new(tr!("Resource Usage")).menu(
                Menu::new()
                    .with_item(MenuItem::new(tr!("All")).menu(create_gauge_menu(None)))
                    .with_item(
                        MenuItem::new(tr!("Virtual Environment"))
                            .menu(create_gauge_menu(Some(RemoteType::Pve))),
                    )
                    .with_item(
                        MenuItem::new(tr!("Backup Server"))
                            .menu(create_gauge_menu(Some(RemoteType::Pbs))),
                    ),
            ),
        )
}

#[cfg(test)]
mod tests {
    use pdm_api_types::views::{RowWidget, WidgetType};

    use super::{Position, new_widget_position};

    fn layout(rows: &[&[(usize, usize)]]) -> Vec<Vec<(Position, RowWidget)>> {
        rows.iter()
            .map(|row| {
                row.iter()
                    .map(|&(row, item)| {
                        let widget = RowWidget {
                            flex: None,
                            title: None,
                            r#type: WidgetType::Sdn,
                        };
                        (Position { row, item }, widget)
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn new_widget_position_is_unused() {
        // a row of three moved above a row of one, then saved, which renumbers the positions
        let saved = layout(&[&[(0, 0), (0, 1), (0, 2)], &[(1, 0)]]);
        assert_eq!(new_widget_position(&saved, 0), Position { row: 0, item: 3 });

        // the same move while still editing, where the widgets keep their positions
        let moved = layout(&[&[(1, 0), (1, 1), (1, 2)], &[(0, 0)]]);
        assert_eq!(new_widget_position(&moved, 0), Position { row: 0, item: 1 });
        assert_eq!(new_widget_position(&moved, 1), Position { row: 1, item: 3 });

        assert_eq!(
            new_widget_position(&layout(&[&[]]), 0),
            Position { row: 0, item: 0 }
        );
    }
}
