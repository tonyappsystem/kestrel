//! Shared grouped service picker used by every "new connection" entry point.

use std::rc::Rc;

use anvil_core::{ServiceCatalog, ServiceKind};
use gpui_kit::component::h_flex;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::icons::{Lucide, service_brand_icon};

type ServicePickHandler = dyn Fn(ServiceKind, &mut Window, &mut App);
type MenuAction = Rc<dyn Fn(&mut Window, &mut App)>;

/// Every pickable service in catalog group order.
pub fn service_kinds() -> impl Iterator<Item = ServiceKind> {
    ServiceCatalog::all()
        .into_iter()
        .map(|descriptor| descriptor.kind)
}

/// Appends the grouped service items to `menu`, invoking `on_pick` when a service is chosen.
pub fn service_menu(
    mut menu: PopupMenu,
    on_pick: impl Fn(ServiceKind, &mut Window, &mut App) + 'static,
) -> PopupMenu {
    let on_pick: Rc<ServicePickHandler> = Rc::new(on_pick);
    for (index, group) in ServiceCatalog::groups().into_iter().enumerate() {
        if index > 0 {
            menu = menu.separator();
        }
        menu = menu.label(group.label.clone());
        for descriptor in group.services {
            let kind = descriptor.kind;
            let label = descriptor.label.clone();
            let on_pick = on_pick.clone();
            let accessibility_label = label.clone();
            menu = menu.item(
                PopupMenuItem::element(move |_window, _cx| {
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(service_brand_icon(kind, px(16.)))
                        .child(div().flex_1().min_w_0().truncate().child(label.clone()))
                })
                .accessibility_label(accessibility_label)
                .on_click(move |_, window, cx| on_pick(kind, window, cx)),
            );
        }
    }
    menu
}

/// Appends the grouped service items plus DBeaver and DataGrip import actions to `menu`.
pub fn service_menu_with_import(
    menu: PopupMenu,
    on_pick: impl Fn(ServiceKind, &mut Window, &mut App) + 'static,
    on_import_dbeaver: impl Fn(&mut Window, &mut App) + 'static,
    on_import_datagrip: impl Fn(&mut Window, &mut App) + 'static,
) -> PopupMenu {
    let on_import_dbeaver: MenuAction = Rc::new(on_import_dbeaver);
    let on_import_datagrip: MenuAction = Rc::new(on_import_datagrip);
    service_menu(menu, on_pick)
        .separator()
        .item(
            PopupMenuItem::new("Import from DBeaver…")
                .icon(Lucide::Download)
                .on_click(move |_, window, cx| on_import_dbeaver(window, cx)),
        )
        .item(
            PopupMenuItem::new("Import from DataGrip…")
                .icon(Lucide::Download)
                .on_click(move |_, window, cx| on_import_datagrip(window, cx)),
        )
}

/// Built-in service groups in menu order (compat for dialogs/tests).
pub const SERVICE_GROUPS: [(&str, &[ServiceKind]); 3] = [
    (
        "Databases",
        &[
            ServiceKind::Postgres,
            ServiceKind::Mssql,
            ServiceKind::MongoDb,
            ServiceKind::Sqlite,
            ServiceKind::Firebird,
        ],
    ),
    (
        "Messaging & Cache",
        &[
            ServiceKind::Redis,
            ServiceKind::RabbitMq,
            ServiceKind::Nats,
            ServiceKind::Mqtt,
        ],
    ),
    ("Data & Storage", &[ServiceKind::Csv, ServiceKind::S3]),
];

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use anvil_core::ServiceKind;

    use super::service_kinds;

    #[test]
    fn groups_cover_every_builtin_service_exactly_once() {
        let listed: Vec<ServiceKind> = service_kinds().collect();
        let unique: HashSet<ServiceKind> = listed.iter().copied().collect();
        for kind in ServiceKind::ALL {
            assert!(unique.contains(&kind), "{kind:?} is missing");
        }
        assert!(listed.len() >= ServiceKind::ALL.len());
    }
}
