use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    sync::Mutex,
};

use atspi::{CoordType, Interface, InterfaceSet, Role};
use atspi_proxies::{
    accessible::AccessibleProxy,
    action::ActionProxy,
    application::ApplicationProxy,
    bus::{BusProxy, StatusProxy},
    component::ComponentProxy,
    editable_text::EditableTextProxy,
    text::TextProxy,
    value::ValueProxy,
};
use tokio::sync::OnceCell;
use zbus::{Connection, fdo::DBusProxy, names::BusName, proxy::CacheProperties};

use crate::{
    accessibility::{
        AccessibilityAdapter, ActionCapabilities, ActionInfo, AppInfo, InspectedCapabilities,
        NodeCapabilities, NodeInfo, ObjectId, Rect, SemanticAction, WindowInfo,
    },
    errors::RuntimeError,
    validation::MAX_TEXT_LIMIT,
};

macro_rules! proxy_builder {
    ($proxy:ident, $connection:expr, $destination:expr, $path:expr) => {{
        $proxy::builder($connection)
            .destination($destination)
            .map_err(atspi_call_error)?
            .path($path)
            .map_err(atspi_call_error)?
            .cache_properties(CacheProperties::No)
            .build()
    }};
}

#[derive(Debug, Default)]
pub struct AtspiAdapter {
    connection: OnceCell<Connection>,
    enable_accessibility: bool,
    // Keyed by unique bus name: each toolkit bridge owns its connection, and the
    // bus never reuses a name.
    toolkits: Mutex<BTreeMap<String, Toolkit>>,
}

/// Toolkits whose bridge advertises operations that do not work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Toolkit {
    Gtk4,
    Qt,
}

impl Toolkit {
    fn identify(name: &str, version: &str) -> Option<Self> {
        match name {
            "GTK" if version.starts_with("4.") => Some(Self::Gtk4),
            "Qt" => Some(Self::Qt),
            _ => None,
        }
    }

    /// Whether `Component.GrabFocus` can focus an object with these actions.
    fn can_focus(self, actions: &ActionCapabilities) -> bool {
        match (self, actions) {
            // NotSupported in every GTK 4 release, and on main as of 2026-12-31:
            // https://gitlab.gnome.org/GNOME/gtk/-/blob/main/gtk/a11y/gtkatspicomponent.c
            (Self::Gtk4, _) | (Self::Qt, ActionCapabilities::Unsupported) => false,
            // Answers false without this action, as for QComboBox. Qt 6.12 added
            // the space:
            // https://github.com/qt/qtbase/blob/v6.12.1/src/gui/accessible/linux/atspiadaptor.cpp
            (Self::Qt, ActionCapabilities::Inspected(actions)) => actions
                .iter()
                .any(|action| matches!(action.name.as_str(), "SetFocus" | "Set Focus")),
            (Self::Qt, ActionCapabilities::InspectionFailed) => true,
        }
    }
}

impl AtspiAdapter {
    /// Interactive desktop use turns the session's accessibility bridge on when a
    /// desktop has it off; diagnostics and tests leave session state untouched.
    pub fn enabling_accessibility() -> Self {
        Self {
            enable_accessibility: true,
            ..Self::default()
        }
    }

    async fn connection(&self) -> Result<&Connection, RuntimeError> {
        self.connection
            .get_or_try_init(|| async {
                let session = Connection::session().await.map_err(|error| {
                    runtime_error(format!(
                        "cannot connect to the signed-in user's D-Bus session: {error}; start this process inside the graphical login session"
                    ))
                })?;
                let status = StatusProxy::new(&session).await.map_err(|error| {
                    runtime_error(format!(
                        "AT-SPI status service is unavailable: {error}; enable accessibility in the desktop settings and ensure at-spi2-core is running"
                    ))
                })?;
                let enabled = status.is_enabled().await.map_err(|error| {
                    runtime_error(format!(
                        "cannot read AT-SPI status: {error}; enable accessibility in the desktop settings"
                    ))
                })?;
                if !enabled && !self.enable_accessibility {
                    return Err(runtime_error(
                        "AT-SPI is disabled for this login session; enable accessibility in the desktop settings, then restart the app and this server",
                    ));
                }
                if !enabled {
                    status.set_is_enabled(true).await.map_err(|error| {
                        runtime_error(format!(
                            "AT-SPI is disabled for this login session and could not be enabled automatically: {error}; enable accessibility in the desktop settings"
                        ))
                    })?;
                    eprintln!(
                        "computer-use-mcp: enabled the session's accessibility bridge because AT-SPI was disabled"
                    );
                }
                let bus = BusProxy::new(&session).await.map_err(|error| {
                    runtime_error(format!(
                        "AT-SPI bus service org.a11y.Bus is unavailable: {error}; ensure at-spi2-core is installed and running"
                    ))
                })?;
                let address = bus.get_address().await.map_err(|error| {
                    runtime_error(format!(
                        "AT-SPI did not provide an accessibility bus address: {error}; restart the accessibility service in the graphical session"
                    ))
                })?;
                zbus::connection::Builder::address(address.as_str())
                    .map_err(|error| {
                        runtime_error(format!("AT-SPI returned an invalid bus address: {error}"))
                    })?
                    .build()
                    .await
                    .map_err(|error| {
                        runtime_error(format!(
                            "cannot connect to the user's AT-SPI accessibility bus: {error}; verify the accessibility service is running in this login session"
                        ))
                    })
            })
            .await
    }

    async fn accessible<'a>(
        connection: &'a Connection,
        object: &'a ObjectId,
    ) -> Result<AccessibleProxy<'a>, RuntimeError> {
        proxy_builder!(
            AccessibleProxy,
            connection,
            object.bus_name.as_str(),
            object.path.as_str()
        )
        .await
        .map_err(atspi_call_error)
    }

    async fn discover_inner(&self) -> Result<Vec<AppInfo>, RuntimeError> {
        let connection = self.connection().await?;
        let root = proxy_builder!(
            AccessibleProxy,
            connection,
            "org.a11y.atspi.Registry",
            "/org/a11y/atspi/accessible/root"
        )
            .await
            .map_err(|error| {
                runtime_error(format!(
                    "AT-SPI registry is unavailable on the accessibility bus: {error}; verify at-spi2-registryd is running"
                ))
            })?;
        let roots = root.get_children().await.map_err(atspi_call_error)?;
        let dbus = DBusProxy::new(connection).await.map_err(atspi_call_error)?;
        let mut apps = Vec::new();
        for root in roots {
            if root.is_null() {
                eprintln!(
                    "computer-use-mcp: AT-SPI registry returned a null application root; skipping it"
                );
                continue;
            }
            let object = match object_id(&root) {
                Ok(object) => object,
                Err(error) => {
                    eprintln!("computer-use-mcp: invalid AT-SPI application identity: {error}");
                    continue;
                }
            };
            match self.discover_app(connection, &dbus, object).await {
                Ok(Some(app)) => apps.push(app),
                Ok(None) => {}
                Err(error) => {
                    eprintln!(
                        "computer-use-mcp: accessible application vanished or is invalid; skipping it: {error}"
                    );
                }
            }
        }
        Ok(apps)
    }

    async fn discover_app(
        &self,
        connection: &Connection,
        dbus: &DBusProxy<'_>,
        object: ObjectId,
    ) -> Result<Option<AppInfo>, RuntimeError> {
        let proxy = Self::accessible(connection, &object).await?;
        let known = self
            .toolkits
            .lock()
            .expect("toolkit lock poisoned")
            .contains_key(&object.bus_name);
        if !known
            && let Ok(application) = proxy_builder!(
                ApplicationProxy,
                connection,
                object.bus_name.as_str(),
                object.path.as_str()
            )
            .await
            && let (Ok(toolkit), Ok(version)) =
                tokio::join!(application.toolkit_name(), application.version())
            && let Some(toolkit) = Toolkit::identify(&toolkit, &version)
        {
            self.toolkits
                .lock()
                .expect("toolkit lock poisoned")
                .insert(object.bus_name.clone(), toolkit);
        }
        let name = proxy.name().await.map_err(atspi_call_error)?;
        let bus_name = BusName::try_from(object.bus_name.as_str()).map_err(|error| {
            runtime_error(format!("invalid AT-SPI application bus name: {error}"))
        })?;
        let pid = dbus
            .get_connection_unix_process_id(bus_name)
            .await
            .map_err(|error| {
                runtime_error(format!(
                    "cannot bind AT-SPI application {:?} to a process ID: {error}",
                    name
                ))
            })?;
        let children = proxy.get_children().await.map_err(atspi_call_error)?;
        let mut windows = Vec::new();
        for child in children {
            if child.is_null() {
                eprintln!(
                    "computer-use-mcp: application returned a null top-level child; skipping it"
                );
                continue;
            }
            let child = object_id(&child)?;
            match Self::window_info(connection, child).await {
                Ok(Some(window)) => windows.push(window),
                Ok(None) => {}
                Err(error) => {
                    eprintln!(
                        "computer-use-mcp: top-level AT-SPI object became stale; skipping it: {error}"
                    );
                }
            }
        }
        if windows.is_empty() {
            return Ok(None);
        }
        Ok(Some(AppInfo {
            object,
            name,
            pid,
            windows,
        }))
    }

    async fn window_info(
        connection: &Connection,
        object: ObjectId,
    ) -> Result<Option<WindowInfo>, RuntimeError> {
        let proxy = Self::accessible(connection, &object).await?;
        let role = proxy.get_role().await.map_err(atspi_call_error)?;
        let role = role.name().to_owned();
        let is_window = matches!(
            role.as_str(),
            "frame" | "dialog" | "window" | "alert" | "file chooser"
        );
        let is_container = matches!(role.as_str(), "filler" | "panel");
        if !is_window && !is_container {
            return Ok(None);
        }
        let title = proxy.name().await.map_err(atspi_call_error)?;
        let states: std::collections::BTreeSet<String> = proxy
            .get_state()
            .await
            .map_err(atspi_call_error)?
            .into_iter()
            .map(|state| state.to_string())
            .collect();
        if is_container {
            // Called only for exact direct children enumerated by the native
            // application root. Qt QWidget exposes its top-level client as a
            // filler, not a frame. This is an accessibility scope, not a join
            // to any compositor window or a source of pixel authority.
            let interfaces = proxy.get_interfaces().await.map_err(atspi_call_error)?;
            if !visible_application_container(
                &role,
                &states,
                interfaces.contains(Interface::Component),
            ) {
                return Ok(None);
            }
        }
        Ok(Some(WindowInfo {
            object,
            title,
            states,
        }))
    }

    async fn read_node_inner(
        &self,
        object: &ObjectId,
        text_limit: usize,
    ) -> Result<NodeInfo, RuntimeError> {
        self.read_node_mode(object, text_limit, true).await
    }

    async fn read_node_mode(
        &self,
        object: &ObjectId,
        text_limit: usize,
        details: bool,
    ) -> Result<NodeInfo, RuntimeError> {
        let connection = self.connection().await?;
        let proxy = Self::accessible(connection, object).await?;
        let (role, name, states, children) = tokio::try_join!(
            async { proxy.get_role().await.map_err(atspi_call_error) },
            async { proxy.name().await.map_err(atspi_call_error) },
            async { proxy.get_state().await.map_err(atspi_call_error) },
            async { proxy.get_children().await.map_err(atspi_call_error) },
        )?;
        let role = role.name().to_owned();
        let states: BTreeSet<_> = states.into_iter().map(|state| state.to_string()).collect();
        let children = children
            .into_iter()
            .filter(|child| !child.is_null())
            .map(|child| object_id(&child))
            .collect::<Result<Vec<_>, _>>()?;

        let node = NodeInfo {
            object: object.clone(),
            role,
            name,
            states,
            children,
            value: None,
            text: None,
            text_truncated: None,
            selected_text: None,
            window_frame: None,
            capabilities: NodeCapabilities::InspectionFailed,
        };
        if !details {
            return Ok(node);
        }
        self.enrich_node_inner(node, text_limit).await
    }

    async fn enrich_node_inner(
        &self,
        node: NodeInfo,
        text_limit: usize,
    ) -> Result<NodeInfo, RuntimeError> {
        let connection = self.connection().await?;
        let object = &node.object;
        let proxy = Self::accessible(connection, object).await?;
        let interface_set = optional(
            object,
            "Accessible",
            "GetInterfaces",
            proxy.get_interfaces().await,
        );

        let actions_future = async {
            if interface_set
                .as_ref()
                .is_some_and(|interfaces| interfaces.contains(Interface::Action))
            {
                match optional(
                    object,
                    "Action",
                    "proxy",
                    action_proxy(connection, object).await,
                ) {
                    Some(action) => {
                        match optional(object, "Action", "GetActions", action.get_actions().await) {
                            Some(actions) => ActionCapabilities::Inspected(
                                actions
                                    .into_iter()
                                    .map(|action| ActionInfo {
                                        name: action.name,
                                        description: action.description,
                                        keybinding: action.keybinding,
                                    })
                                    .collect(),
                            ),
                            None => ActionCapabilities::InspectionFailed,
                        }
                    }
                    None => ActionCapabilities::InspectionFailed,
                }
            } else {
                ActionCapabilities::Unsupported
            }
        };
        let has_component = interface_set
            .as_ref()
            .is_some_and(|interfaces| interfaces.contains(Interface::Component));
        let frame_future = async {
            if has_component {
                match optional(
                    object,
                    "Component",
                    "proxy",
                    component_proxy(connection, object).await,
                ) {
                    Some(component) => optional(
                        object,
                        "Component",
                        "GetExtents(Window)",
                        component.get_extents(CoordType::Window).await,
                    )
                    .map(rect),
                    None => None,
                }
            } else {
                None
            }
        };
        let text_future = async {
            if interface_set
                .as_ref()
                .is_some_and(|interfaces| interfaces.contains(Interface::Text))
            {
                read_text_metadata(connection, object, text_limit).await
            } else {
                (None, None, None)
            }
        };
        let has_value = interface_set
            .as_ref()
            .is_some_and(|interfaces| interfaces.contains(Interface::Value));
        let value_future = async {
            if has_value {
                read_value_metadata(connection, object).await
            } else {
                None
            }
        };
        let (actions, window_frame, (text, text_truncated, selected_text), value) =
            tokio::join!(actions_future, frame_future, text_future, value_future);
        let toolkit = self
            .toolkits
            .lock()
            .expect("toolkit lock poisoned")
            .get(&object.bus_name)
            .copied();
        let focus = has_component && toolkit.is_none_or(|toolkit| toolkit.can_focus(&actions));
        // On a Qt dropdown item, Toggle only highlights it: the item then reads as
        // selected while the dropdown keeps its value.
        // https://github.com/qt/qtbase/blob/v6.12.1/src/widgets/accessible/itemviews.cpp
        let actions = if toolkit == Some(Toolkit::Qt)
            && node.role == "list item"
            && matches!(&actions, ActionCapabilities::Inspected(actions)
                if matches!(actions.as_slice(), [action] if action.name == "Toggle"))
            && optional(
                object,
                "Accessible",
                "Parent",
                in_combo_box(connection, object).await,
            )
            .unwrap_or(false)
        {
            ActionCapabilities::Unsupported
        } else {
            actions
        };

        let capabilities = match interface_set {
            Some(interfaces) => NodeCapabilities::Inspected(InspectedCapabilities {
                actions,
                component: has_component,
                focus,
                editable_text: has_text_editing_interfaces(&interfaces),
                value: has_value,
            }),
            None => NodeCapabilities::InspectionFailed,
        };
        Ok(NodeInfo {
            value,
            text,
            text_truncated,
            selected_text,
            capabilities,
            window_frame,
            ..node
        })
    }

    async fn act_inner(
        &self,
        object: &ObjectId,
        action: SemanticAction,
    ) -> Result<(), RuntimeError> {
        let connection = self.connection().await?;
        match action {
            SemanticAction::InvokeAction(index) => {
                let proxy = action_proxy(connection, object).await?;
                reported_ok(
                    proxy.do_action(index).await.map_err(atspi_call_error)?,
                    "AT-SPI action reported failure",
                )?;
            }
            SemanticAction::GrabFocus => {
                let proxy = component_proxy(connection, object).await?;
                reported_ok(
                    proxy.grab_focus().await.map_err(atspi_call_error)?,
                    "AT-SPI Component.GrabFocus reported failure",
                )?;
            }
            SemanticAction::ReplaceText(value) => {
                let mut editor = AtspiTextEditor {
                    component: component_proxy(connection, object).await?,
                    editable: editable_text_proxy(connection, object).await?,
                    text: text_proxy(connection, object).await?,
                    accessible: Self::accessible(connection, object).await?,
                };
                replace_text(&mut editor, &value).await?;
            }
            SemanticAction::SetNumericValue(value) => {
                value_proxy(connection, object)
                    .await?
                    .set_current_value(value)
                    .await
                    .map_err(atspi_call_error)?;
            }
        }
        Ok(())
    }

    async fn activate_inner(&self, object: &ObjectId) -> Result<bool, RuntimeError> {
        let connection = self.connection().await?;
        let proxy = component_proxy(connection, object).await?;
        proxy.grab_focus().await.map_err(atspi_call_error)
    }
}

/// Qt nests dropdown items in a list directly inside the combo box; it leaves the
/// popup container out of the tree.
async fn in_combo_box(connection: &Connection, item: &ObjectId) -> Result<bool, RuntimeError> {
    let mut object = item.clone();
    for _ in 0..2 {
        let parent = AtspiAdapter::accessible(connection, &object)
            .await?
            .parent()
            .await
            .map_err(atspi_call_error)?;
        if parent.is_null() {
            return Ok(false);
        }
        object = object_id(&parent)?;
    }
    let role = AtspiAdapter::accessible(connection, &object)
        .await?
        .get_role()
        .await
        .map_err(atspi_call_error)?;
    Ok(role == Role::ComboBox)
}

impl AccessibilityAdapter for AtspiAdapter {
    async fn enrich_summary(
        &self,
        node: NodeInfo,
        text_limit: usize,
    ) -> Result<NodeInfo, RuntimeError> {
        self.enrich_node_inner(node, text_limit).await
    }
    fn discover(&self) -> impl Future<Output = Result<Vec<AppInfo>, RuntimeError>> + Send + '_ {
        self.discover_inner()
    }

    fn read_node<'a>(
        &'a self,
        object: &'a ObjectId,
        text_limit: usize,
    ) -> impl Future<Output = Result<NodeInfo, RuntimeError>> + Send + 'a {
        self.read_node_inner(object, text_limit)
    }

    async fn read_summary<'a>(
        &'a self,
        object: &'a ObjectId,
        _text_limit: usize,
        child_limit: usize,
    ) -> Result<crate::accessibility::NodeSummary, RuntimeError> {
        let mut node = self.read_node_mode(object, 0, false).await?;
        let children_truncated = node.children.len() > child_limit;
        node.children.truncate(child_limit);
        Ok(crate::accessibility::NodeSummary {
            node,
            details_ready: false,
            children_truncated,
        })
    }

    fn act<'a>(
        &'a self,
        object: &'a ObjectId,
        action: SemanticAction,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send + 'a {
        self.act_inner(object, action)
    }

    fn activate<'a>(
        &'a self,
        object: &'a ObjectId,
    ) -> impl Future<Output = Result<bool, RuntimeError>> + Send + 'a {
        self.activate_inner(object)
    }
}

async fn action_proxy<'a>(
    connection: &'a Connection,
    object: &'a ObjectId,
) -> Result<ActionProxy<'a>, RuntimeError> {
    proxy_builder!(
        ActionProxy,
        connection,
        object.bus_name.as_str(),
        object.path.as_str()
    )
    .await
    .map_err(atspi_call_error)
}

async fn component_proxy<'a>(
    connection: &'a Connection,
    object: &'a ObjectId,
) -> Result<ComponentProxy<'a>, RuntimeError> {
    proxy_builder!(
        ComponentProxy,
        connection,
        object.bus_name.as_str(),
        object.path.as_str()
    )
    .await
    .map_err(atspi_call_error)
}

async fn text_proxy<'a>(
    connection: &'a Connection,
    object: &'a ObjectId,
) -> Result<TextProxy<'a>, RuntimeError> {
    proxy_builder!(
        TextProxy,
        connection,
        object.bus_name.as_str(),
        object.path.as_str()
    )
    .await
    .map_err(atspi_call_error)
}

async fn editable_text_proxy<'a>(
    connection: &'a Connection,
    object: &'a ObjectId,
) -> Result<EditableTextProxy<'a>, RuntimeError> {
    proxy_builder!(
        EditableTextProxy,
        connection,
        object.bus_name.as_str(),
        object.path.as_str()
    )
    .await
    .map_err(atspi_call_error)
}

async fn value_proxy<'a>(
    connection: &'a Connection,
    object: &'a ObjectId,
) -> Result<ValueProxy<'a>, RuntimeError> {
    proxy_builder!(
        ValueProxy,
        connection,
        object.bus_name.as_str(),
        object.path.as_str()
    )
    .await
    .map_err(atspi_call_error)
}

async fn read_text_metadata(
    connection: &Connection,
    object: &ObjectId,
    text_limit: usize,
) -> (Option<String>, Option<bool>, Option<String>) {
    let Some(proxy) = optional(
        object,
        "Text",
        "proxy",
        text_proxy(connection, object).await,
    ) else {
        return (None, None, None);
    };

    let (text, text_truncated) = match optional(
        object,
        "Text",
        "CharacterCount",
        proxy.character_count().await,
    ) {
        Some(count) => match bounded_text_end(count, text_limit) {
            Some((end, truncated)) => {
                match optional(object, "Text", "GetText", proxy.get_text(0, end).await) {
                    Some(value) => {
                        let (value, provider_truncated) =
                            limit_metadata_with_truncation(value, text_limit);
                        if provider_truncated {
                            eprintln!(
                                "computer-use-mcp: AT-SPI Text.GetText provider exceeded the configured {text_limit}-character budget for object={}{}; clamped locally",
                                object.bus_name, object.path
                            );
                        }
                        (Some(value), Some(truncated || provider_truncated))
                    }
                    None => (None, None),
                }
            }
            None => {
                eprintln!(
                    "computer-use-mcp: optional AT-SPI metadata unavailable: object={}{} interface=Text member=CharacterCount error=negative character count {count}",
                    object.bus_name, object.path
                );
                (None, None)
            }
        },
        None => (None, None),
    };

    let selected_text = match optional(
        object,
        "Text",
        "GetNSelections",
        proxy.get_n_selections().await,
    ) {
        Some(count) if count > 0 => {
            match optional(object, "Text", "GetSelection", proxy.get_selection(0).await) {
                Some((start, end)) if start >= 0 && end >= start => {
                    let bounded_end = bounded_selection_end(start, end, text_limit)
                        .expect("selection range was checked above");
                    if bounded_end < end {
                        eprintln!(
                            "computer-use-mcp: capping AT-SPI selected text read at {text_limit} characters for object={}{}",
                            object.bus_name, object.path
                        );
                    }
                    optional(
                        object,
                        "Text",
                        "GetText(selection)",
                        // Toolkits can invalidate a selection between these D-Bus calls.
                        proxy
                            .get_text(start, bounded_end)
                            .await
                            .map(|value| limit_metadata(value, text_limit)),
                    )
                }
                Some((start, end)) => {
                    eprintln!(
                        "computer-use-mcp: optional AT-SPI selected text unavailable: invalid range ({start}, {end}) for object={}{}",
                        object.bus_name, object.path
                    );
                    None
                }
                None => None,
            }
        }
        _ => None,
    };
    (text, text_truncated, selected_text)
}

fn bounded_selection_end(start: i32, end: i32, text_limit: usize) -> Option<i32> {
    (start >= 0 && end >= start)
        .then(|| end.min(start.saturating_add(i32::try_from(text_limit).unwrap_or(i32::MAX))))
}

fn bounded_text_end(count: i32, text_limit: usize) -> Option<(i32, bool)> {
    (count >= 0).then(|| {
        let end = count.min(i32::try_from(text_limit).unwrap_or(i32::MAX));
        (end, count > end)
    })
}

fn has_text_editing_interfaces(interfaces: &InterfaceSet) -> bool {
    interfaces.contains(Interface::Component)
        && interfaces.contains(Interface::Text)
        && interfaces.contains(Interface::EditableText)
}

pub(crate) struct TextReadback {
    pub(crate) actual: String,
    pub(crate) character_count: i32,
    pub(crate) truncated: bool,
}

impl TextReadback {
    fn matches(&self, expected: &str) -> bool {
        !self.truncated
            && self.actual == expected
            && usize::try_from(self.character_count).ok() == Some(expected.chars().count())
    }
}

/// Operations on one exact editable object. Reads must be fresh and bounded;
/// `read_focused` confirms keyboard focus and a non-defunct target.
pub(crate) trait TextEditor {
    fn grab_focus(&mut self) -> impl Future<Output = Result<bool, RuntimeError>> + Send;
    fn read_focused(&mut self) -> impl Future<Output = Result<bool, RuntimeError>> + Send;
    fn read_text(&mut self) -> impl Future<Output = Result<TextReadback, RuntimeError>> + Send;
    fn set_text<'a>(
        &'a mut self,
        value: &'a str,
    ) -> impl Future<Output = Result<bool, RuntimeError>> + Send + 'a;
    fn delete_text(
        &mut self,
        count: i32,
    ) -> impl Future<Output = Result<bool, RuntimeError>> + Send;
    fn insert_text<'a>(
        &'a mut self,
        value: &'a str,
        byte_length: i32,
    ) -> impl Future<Output = Result<bool, RuntimeError>> + Send + 'a;
}

struct AtspiTextEditor<'a> {
    component: ComponentProxy<'a>,
    editable: EditableTextProxy<'a>,
    text: TextProxy<'a>,
    accessible: AccessibleProxy<'a>,
}

impl TextEditor for AtspiTextEditor<'_> {
    async fn grab_focus(&mut self) -> Result<bool, RuntimeError> {
        self.component.grab_focus().await.map_err(atspi_call_error)
    }

    async fn read_focused(&mut self) -> Result<bool, RuntimeError> {
        let states = self
            .accessible
            .get_state()
            .await
            .map_err(atspi_call_error)?;
        Ok(states.contains(atspi::State::Focused) && !states.contains(atspi::State::Defunct))
    }

    async fn read_text(&mut self) -> Result<TextReadback, RuntimeError> {
        read_full_text(&self.text).await
    }

    async fn set_text<'a>(&'a mut self, value: &'a str) -> Result<bool, RuntimeError> {
        self.editable
            .set_text_contents(value)
            .await
            .map_err(atspi_call_error)
    }

    async fn delete_text(&mut self, count: i32) -> Result<bool, RuntimeError> {
        self.editable
            .delete_text(0, count)
            .await
            .map_err(atspi_call_error)
    }

    async fn insert_text<'a>(
        &'a mut self,
        value: &'a str,
        byte_length: i32,
    ) -> Result<bool, RuntimeError> {
        self.editable
            .insert_text(0, value, byte_length)
            .await
            .map_err(atspi_call_error)
    }
}

pub(crate) async fn replace_text(
    editor: &mut impl TextEditor,
    expected: &str,
) -> Result<(), RuntimeError> {
    // GTK4 can expose valid EditableText while Component.GrabFocus returns
    // NotSupported. A fresh exact focused/non-defunct read already establishes
    // the required element focus; do not mutate focus redundantly.
    if !editor.read_focused().await? && !editor.grab_focus().await? {
        // KWrite can refuse GrabFocus while the exact editor already has focus.
        // Confirm its current state rather than trusting the source observation.
        reported_ok(
            editor.read_focused().await?,
            "AT-SPI Component.GrabFocus reported failure before text replacement; refusing to set text on an unfocused element",
        )?;
        eprintln!(
            "computer-use-mcp: AT-SPI GrabFocus refused; fresh target focus verified before text replacement"
        );
    }
    reported_ok(
        editor.set_text(expected).await?,
        "AT-SPI EditableText replacement reported failure",
    )?;

    let readback = editor.read_text().await?;
    if readback.matches(expected) {
        return Ok(());
    }
    if readback.truncated || readback.character_count < 0 {
        return Err(text_replacement_error(readback.character_count));
    }

    let insert_length = i32::try_from(expected.len())
        .map_err(|_| runtime_error("AT-SPI replacement text is too large to insert"))?;
    reported_ok(
        editor.delete_text(readback.character_count).await?,
        "AT-SPI EditableText delete reported failure",
    )?;
    reported_ok(
        editor.insert_text(expected, insert_length).await?,
        "AT-SPI EditableText insert reported failure",
    )?;
    let readback = editor.read_text().await?;
    if readback.matches(expected) {
        Ok(())
    } else {
        Err(text_replacement_error(readback.character_count))
    }
}

fn visible_application_container(
    role: &str,
    states: &std::collections::BTreeSet<String>,
    component: bool,
) -> bool {
    matches!(role, "filler" | "panel")
        && component
        && states.contains("showing")
        && !states.contains("defunct")
        && !states.contains("stale")
}

fn text_replacement_error(character_count: i32) -> RuntimeError {
    runtime_error(format!(
        "AT-SPI text replacement unverified (character_count={character_count})"
    ))
}

/// A D-Bus write that reports failure as `false` instead of erroring must
/// fail the action explicitly rather than continuing silently.
fn reported_ok(ok: bool, message: &str) -> Result<(), RuntimeError> {
    if ok {
        Ok(())
    } else {
        Err(runtime_error(message))
    }
}

/// Fresh full-text read-back: the only proof a replacement landed, since an
/// ignored write still reports success.
async fn read_full_text(text: &TextProxy<'_>) -> Result<TextReadback, RuntimeError> {
    let count = text.character_count().await.map_err(atspi_call_error)?;
    let (end, source_truncated) = bounded_text_end(count, MAX_TEXT_LIMIT).ok_or_else(|| {
        runtime_error("AT-SPI Text.CharacterCount was negative; replacement cannot be verified")
    })?;
    let actual = text.get_text(0, end).await.map_err(atspi_call_error)?;
    let (actual, provider_truncated) = limit_metadata_with_truncation(actual, MAX_TEXT_LIMIT);
    Ok(TextReadback {
        actual,
        character_count: count,
        truncated: source_truncated || provider_truncated,
    })
}

async fn read_value_metadata(connection: &Connection, object: &ObjectId) -> Option<String> {
    let proxy = optional(
        object,
        "Value",
        "proxy",
        value_proxy(connection, object).await,
    )?;
    // Value.Text has no range argument in the AT-SPI API. Do not request an
    // unrestricted provider string; CurrentValue is the bounded source we can
    // safely expose at this boundary.
    optional(object, "Value", "CurrentValue", proxy.current_value().await)
        .map(|value| value.to_string())
}

fn limit_metadata(value: String, text_limit: usize) -> String {
    limit_metadata_with_truncation(value, text_limit).0
}

fn limit_metadata_with_truncation(value: String, text_limit: usize) -> (String, bool) {
    let mut chars = value.chars();
    let value = chars.by_ref().take(text_limit).collect();
    (value, chars.next().is_some())
}

fn optional<T, E: std::fmt::Display>(
    object: &ObjectId,
    interface: &str,
    member: &str,
    result: Result<T, E>,
) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            eprintln!(
                "computer-use-mcp: optional AT-SPI metadata unavailable: object={}{} interface={interface} member={member} error={error}",
                object.bus_name, object.path
            );
            None
        }
    }
}

fn object_id(reference: &atspi::ObjectRefOwned) -> Result<ObjectId, RuntimeError> {
    let bus_name = reference
        .name_as_str()
        .ok_or_else(|| runtime_error("AT-SPI object reference has no bus name"))?;
    Ok(ObjectId {
        bus_name: bus_name.to_owned(),
        path: reference.path_as_str().to_owned(),
    })
}

fn rect((x, y, width, height): (i32, i32, i32, i32)) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

fn atspi_call_error(error: impl std::fmt::Display) -> RuntimeError {
    runtime_error(format!(
        "AT-SPI call failed (the object may be stale or its advertised interface may be unsupported): {error}"
    ))
}

fn runtime_error(message: impl Into<String>) -> RuntimeError {
    RuntimeError::new(
        "backend_failed",
        message,
        crate::errors::ToolOutcome::NotStarted,
        true,
        "Retry after calling observe. If the failure persists, inspect server diagnostics.",
    )
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::{
        AtspiAdapter, TextEditor, TextReadback, bounded_selection_end, bounded_text_end,
        has_text_editing_interfaces, limit_metadata_with_truncation, optional, replace_text,
    };
    use crate::accessibility::{AccessibilityAdapter, ActionCapabilities, ActionInfo, ObjectId};

    #[test]
    fn focus_follows_the_toolkit_and_its_actions() {
        let actions = |names: &[&str]| {
            ActionCapabilities::Inspected(
                names
                    .iter()
                    .map(|name| ActionInfo {
                        name: (*name).into(),
                        description: String::new(),
                        keybinding: String::new(),
                    })
                    .collect(),
            )
        };
        for (name, version, names, expected) in [
            ("GTK", "4.0.0", &["click"][..], Some(false)),
            ("GTK", "4.24.2", &["click"], Some(false)),
            ("GTK", "3.24.1", &["click"], None),
            ("GTK", "5.0.0", &["click"], None),
            ("Qt", "5.15.19", &["Press", "SetFocus"], Some(true)),
            ("Qt", "6.12.1", &["Press", "Set Focus"], Some(true)),
            ("Qt", "6.12.1", &["ShowMenu", "Press"], Some(false)),
            ("Chromium", "4.0", &["click"], None),
            ("", "", &[], None),
        ] {
            assert_eq!(
                super::Toolkit::identify(name, version)
                    .map(|toolkit| toolkit.can_focus(&actions(names))),
                expected,
                "{name} {version} {names:?}"
            );
        }
    }

    #[test]
    fn qt_application_client_container_requires_showing_component_and_live_state() {
        let mut states = std::collections::BTreeSet::from(["showing".to_owned()]);
        assert!(super::visible_application_container(
            "filler", &states, true
        ));
        assert!(!super::visible_application_container(
            "filler", &states, false
        ));
        assert!(!super::visible_application_container(
            "label", &states, true
        ));
        states.insert("defunct".into());
        assert!(!super::visible_application_container(
            "filler", &states, true
        ));
        states.clear();
        assert!(!super::visible_application_container(
            "panel", &states, true
        ));
    }

    #[test]
    fn inconsistent_advertised_interfaces_are_optional_metadata_loss() {
        let object = ObjectId {
            bus_name: ":1.2".into(),
            path: "/stale".into(),
        };
        for error in [
            zbus::fdo::Error::UnknownInterface("Value disappeared".into()),
            zbus::fdo::Error::UnknownObject("object disappeared".into()),
            zbus::fdo::Error::UnknownProperty("old toolkit".into()),
            zbus::fdo::Error::UnknownMethod("old toolkit".into()),
        ] {
            assert!(optional::<(), _>(&object, "Value", "Text", Err(error)).is_none());
        }
    }

    #[test]
    fn selected_text_range_is_bounded_before_the_dbus_read() {
        assert_eq!(bounded_selection_end(10, 100, 5), Some(15));
        assert_eq!(bounded_selection_end(10, 100, 0), Some(10));
        assert_eq!(bounded_selection_end(-1, 10, 5), None);
        assert_eq!(bounded_selection_end(10, 9, 5), None);
    }

    #[test]
    fn ordinary_text_range_is_bounded_before_the_dbus_read_and_reports_truncation() {
        assert_eq!(bounded_text_end(100, 5), Some((5, true)));
        assert_eq!(bounded_text_end(5, 5), Some((5, false)));
        assert_eq!(bounded_text_end(0, 0), Some((0, false)));
        assert_eq!(bounded_text_end(-1, 5), None);
    }

    #[test]
    fn ordinary_text_read_reclamps_an_overlong_provider_response() {
        let (requested_end, source_truncated) = bounded_text_end(2, 2).expect("valid count");
        let mut requested_range = None;
        let mut provider = |start, end| {
            requested_range = Some((start, end));
            // This fake provider ignores the bounded end and returns one extra
            // Unicode scalar value, as an out-of-contract toolkit may do.
            "A😀B".to_owned()
        };

        let (value, provider_truncated) =
            limit_metadata_with_truncation(provider(0, requested_end), 2);

        assert_eq!(requested_range, Some((0, 2)));
        assert_eq!(value, "A😀");
        assert!(!source_truncated);
        assert!(provider_truncated);
    }

    #[test]
    fn text_replacement_verify_passes_on_exact_read_back() {
        for (actual, character_count) in [("https://mail.proton.me", 22), ("", 0), ("λ🙂", 2)] {
            assert!(
                TextReadback {
                    actual: actual.into(),
                    character_count,
                    truncated: false
                }
                .matches(actual)
            );
        }
    }

    #[test]
    fn text_replacement_requires_component_text_and_editable_text() {
        assert!(has_text_editing_interfaces(&atspi::InterfaceSet::new(
            atspi::Interface::Component | atspi::Interface::Text | atspi::Interface::EditableText,
        )));
        assert!(!has_text_editing_interfaces(&atspi::InterfaceSet::new(
            atspi::Interface::Text | atspi::Interface::EditableText,
        )));
    }

    #[tokio::test]
    async fn text_replacement_orchestration_orders_fallback_and_uses_utf8_length() {
        let mut editor = IgnoredSetEditor::default();
        let expected = "λ🙂";
        replace_text(&mut editor, expected).await.unwrap();

        assert_eq!(
            editor.steps,
            [
                "focus_verify",
                "focus",
                "set",
                "verify",
                "delete_insert",
                "insert",
                "verify"
            ]
        );
        assert_eq!(editor.insert_lengths, [expected.len() as i32]);
        assert_eq!(editor.actual, expected);
    }

    #[tokio::test]
    async fn freshly_focused_replacement_skips_focus_and_false_reply_is_reverified() {
        let mut focused = IgnoredSetEditor {
            focused: true,
            ..Default::default()
        };
        replace_text(&mut focused, "café").await.unwrap();
        assert_eq!(
            focused.steps,
            [
                "focus_verify",
                "set",
                "verify",
                "delete_insert",
                "insert",
                "verify"
            ]
        );
        let mut refused = IgnoredSetEditor {
            focus_refused: true,
            focus_on_refusal: true,
            ..Default::default()
        };
        replace_text(&mut refused, "café").await.unwrap();
        assert_eq!(
            &refused.steps[..3],
            ["focus_verify", "focus", "focus_verify"]
        );
        assert_eq!(refused.actual, "café");
    }

    #[tokio::test]
    async fn text_replacement_refuses_when_focus_state_cannot_be_read() {
        let mut editor = IgnoredSetEditor {
            focus_refused: true,
            focus_error: Some(super::runtime_error("focus state unavailable")),
            ..Default::default()
        };
        let error = replace_text(&mut editor, "x")
            .await
            .expect_err("a failed fresh focus query must stop replacement");
        assert_eq!(error.message, "focus state unavailable");
        assert_eq!(editor.steps, ["focus_verify"]);
        assert!(editor.actual.is_empty());
    }

    #[tokio::test]
    async fn text_replacement_rejects_truncated_final_readback() {
        let mut editor = IgnoredSetEditor {
            reads: VecDeque::from([
                TextReadback {
                    actual: String::new(),
                    character_count: 0,
                    truncated: false,
                },
                TextReadback {
                    actual: "x".into(),
                    character_count: 1,
                    truncated: true,
                },
            ]),
            ..Default::default()
        };
        let error = replace_text(&mut editor, "x")
            .await
            .expect_err("truncated readback must not prove replacement");

        assert_eq!(
            error.message,
            "AT-SPI text replacement unverified (character_count=1)"
        );
    }

    #[derive(Default)]
    struct IgnoredSetEditor {
        steps: Vec<&'static str>,
        actual: String,
        reads: VecDeque<TextReadback>,
        focus_refused: bool,
        focus_on_refusal: bool,
        focused: bool,
        focus_error: Option<crate::errors::RuntimeError>,
        insert_lengths: Vec<i32>,
    }

    impl TextEditor for IgnoredSetEditor {
        async fn grab_focus(&mut self) -> Result<bool, crate::errors::RuntimeError> {
            self.steps.push("focus");
            self.focused = !self.focus_refused || self.focus_on_refusal;
            Ok(!self.focus_refused)
        }

        async fn read_focused(&mut self) -> Result<bool, crate::errors::RuntimeError> {
            self.steps.push("focus_verify");
            self.focus_error.take().map_or(Ok(self.focused), Err)
        }

        async fn set_text<'a>(
            &'a mut self,
            _value: &'a str,
        ) -> Result<bool, crate::errors::RuntimeError> {
            self.steps.push("set");
            Ok(true)
        }

        async fn read_text(&mut self) -> Result<TextReadback, crate::errors::RuntimeError> {
            self.steps.push("verify");
            Ok(self.reads.pop_front().unwrap_or_else(|| TextReadback {
                actual: self.actual.clone(),
                character_count: self.actual.chars().count() as i32,
                truncated: false,
            }))
        }

        async fn delete_text(&mut self, count: i32) -> Result<bool, crate::errors::RuntimeError> {
            assert_eq!(count as usize, self.actual.chars().count());
            self.steps.push("delete_insert");
            self.actual.clear();
            Ok(true)
        }

        async fn insert_text<'a>(
            &'a mut self,
            value: &'a str,
            byte_length: i32,
        ) -> Result<bool, crate::errors::RuntimeError> {
            assert_eq!(byte_length as usize, value.len());
            self.steps.push("insert");
            self.insert_lengths.push(byte_length);
            self.actual.push_str(value);
            Ok(true)
        }
    }

    #[test]
    fn text_replacement_verify_fails_closed_on_mismatch() {
        for (actual, character_count, truncated) in [
            ("", 0, false),
            ("x", -1, false),
            ("y", 1, false),
            ("x", 1, true),
        ] {
            assert!(
                !TextReadback {
                    actual: actual.into(),
                    character_count,
                    truncated
                }
                .matches("x")
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires a live graphical session with AT-SPI enabled"]
    async fn live_discovery_is_non_mutating() {
        let apps = AtspiAdapter::default()
            .discover()
            .await
            .expect("discover live AT-SPI apps");
        for app in apps {
            assert!(app.pid > 0);
            assert!(!app.name.is_empty());
            assert!(!app.windows.is_empty());
        }
    }
}
