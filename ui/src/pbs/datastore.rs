use std::rc::Rc;

use yew::{
    Component, Properties,
    virtual_dom::{Key, VComp, VNode},
};

use pwt::{css::FlexFit, props::WidgetBuilder, tr, widget::TabBarItem};

use pbs_api_types::{DataStoreConfig, MaintenanceType};
use pdm_api_types::resource::PbsDatastoreResource;

use crate::pbs::SnapshotList;

mod overview;
use overview::DataStoreOverview;

#[derive(Properties, PartialEq)]
pub struct DatastorePanel {
    remote: String,
    config: DataStoreConfig,
    /// The resource of the datastore, which carries its status.
    status: Option<PbsDatastoreResource>,
}

impl DatastorePanel {
    pub fn new(
        remote: String,
        config: DataStoreConfig,
        status: Option<PbsDatastoreResource>,
    ) -> Self {
        yew::props!(Self {
            remote,
            config,
            status
        })
    }
}

impl From<DatastorePanel> for VNode {
    fn from(val: DatastorePanel) -> Self {
        // Key by datastore: the tab panel keeps visited tabs mounted, so reusing it for another
        // datastore would carry over their state, like the expanded namespaces.
        let key = Key::from(val.config.name.as_str());
        VComp::new::<DatastorePanelComp>(Rc::new(val), Some(key)).into()
    }
}

#[doc(hidden)]
struct DatastorePanelComp {}

impl Component for DatastorePanelComp {
    type Message = ();
    type Properties = DatastorePanel;

    fn create(_ctx: &yew::Context<Self>) -> Self {
        Self {}
    }

    fn view(&self, ctx: &yew::Context<Self>) -> yew::Html {
        let props = ctx.props();
        let offline = props
            .config
            .get_maintenance_mode()
            .is_some_and(|mode| mode.ty == MaintenanceType::Offline);

        pwt::widget::TabPanel::new()
            .router(true)
            .class(FlexFit)
            .title(tr!("Datastore {0}", props.config.name))
            .with_item_builder(
                TabBarItem::new()
                    .key("overview")
                    .label(tr!("Overview"))
                    .icon_class("fa fa-tachometer"),
                {
                    let remote = props.remote.clone();
                    let config = props.config.clone();
                    let status = props.status.clone();
                    move |_| {
                        DataStoreOverview::new(remote.clone(), config.clone(), status.clone())
                            .into()
                    }
                },
            )
            .with_item_builder(
                TabBarItem::new()
                    .key("content")
                    .label(tr!("Content"))
                    .disabled(offline)
                    .tip(
                        offline.then_some(
                            tr!(
                                "Not available if the datastore is in maintenance mode \"offline\"."
                            )
                            .into(),
                        ),
                    )
                    .icon_class("fa fa-th"),
                {
                    let remote = props.remote.clone();
                    let name = props.config.name.clone();
                    move |_| SnapshotList::new(remote.clone(), name.clone()).into()
                },
            )
            .into()
    }
}
