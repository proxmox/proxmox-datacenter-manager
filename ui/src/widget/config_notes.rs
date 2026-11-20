use proxmox_yew_comp::NotesView;
use pwt::prelude::*;
use serde_json::Value;

/// Markdown notes stored at `url`, read with their digest and saved with it. The `params` object
/// selects the notes at an endpoint that holds those of several objects.
pub(crate) fn config_notes(url: AttrValue, params: Option<Value>, editable: bool) -> NotesView {
    let load_params = params.clone();
    let mut notes = NotesView::new((
        move |url: AttrValue| {
            let params = load_params.clone();
            async move {
                proxmox_yew_comp::http_get_full(&*url, params)
                    .await
                    .map_err(crate::shown_error)
            }
        },
        url.clone(),
    ));
    if editable {
        notes.set_on_submit(move |notes| {
            let url = url.clone();
            let params = params.clone();
            async move {
                let mut data = serde_json::to_value(notes)?;
                if let (Some(data), Some(Value::Object(params))) = (data.as_object_mut(), params) {
                    data.extend(params);
                }
                proxmox_yew_comp::http_put(&*url, Some(data))
                    .await
                    .map_err(crate::shown_error)
            }
        });
    }
    notes
}
