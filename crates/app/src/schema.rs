//! Schema browser: the tables, columns and other objects of the selected connection.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::ops::Range;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tuplebase_core::config::{Connection, Family};
use tuplebase_core::db::{ColumnInfo, Db, ObjectInfo, ObjectKind, TableInfo};
use tuplebase_core::schema_map::TableRef;

use crate::completions::SchemaNames;
use crate::runtime::io;
use crate::tree_nav::{self, TreeCollapse, TreeDown, TreeExpand, TreeOpen, TreeUp};

const TABLE_ICON: &[u8] = include_bytes!("../../../assets/icons/table-2.svg");
const VIEW_ICON: &[u8] = include_bytes!("../../../assets/icons/eye.svg");
const ROW_HEIGHT: f32 = 30.;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TableKey {
    schema: String,
    table: String,
}

pub(crate) enum Columns {
    Loading,
    Loaded(Vec<ColumnInfo>),
    Failed,
}

/// One visible line of the tree.
#[derive(Clone, Debug, PartialEq)]
enum Row {
    Schema {
        name: String,
        tables: usize,
        collapsed: bool,
    },
    Table {
        key: TableKey,
        is_view: bool,
        expanded: bool,
    },
    Column {
        name: String,
        data_type: String,
    },
    /// Everything of one kind besides tables, such as a schema's functions.
    Group {
        schema: String,
        kind: ObjectKind,
        count: usize,
        open: bool,
    },
    Object(ObjectInfo),
    /// The indexes of an expanded collection, as one group under its fields.
    Indexes {
        key: TableKey,
        count: usize,
        open: bool,
    },
    /// One index in a collection's open group.
    Index(ObjectInfo),
    Note(&'static str),
}

/// A row that does something. The arrow keys stop on these and pass the others.
#[derive(Clone, Debug, PartialEq)]
enum Target {
    Schema(String),
    Table(TableKey),
    Group(String, ObjectKind),
    /// An object whose definition a click shows.
    Object(ObjectInfo),
    Indexes(TableKey),
}

impl Row {
    fn target(&self) -> Option<Target> {
        match self {
            Row::Schema { name, .. } => Some(Target::Schema(name.clone())),
            Row::Table { key, .. } => Some(Target::Table(key.clone())),
            Row::Group { schema, kind, .. } => Some(Target::Group(schema.clone(), *kind)),
            Row::Object(object) | Row::Index(object) if object.kind.has_definition() => {
                Some(Target::Object(object.clone()))
            }
            Row::Indexes { key, .. } => Some(Target::Indexes(key.clone())),
            Row::Column { .. } | Row::Object(_) | Row::Index(_) | Row::Note(_) => None,
        }
    }
}

/// What a click on an object asks the database for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Lookup {
    /// The statement that creates it.
    Definition,
    /// A call of a function or procedure, with placeholders for its values.
    Call,
}

/// Fetches the SQL a lookup puts in the editor. UI tests swap in a fake, since their
/// runtime never runs I/O.
pub(crate) type FetchSql = Rc<
    dyn Fn(Connection, ObjectInfo, Lookup) -> Pin<Box<dyn Future<Output = anyhow::Result<String>>>>,
>;

fn fetch_from(db: Arc<Db>) -> FetchSql {
    Rc::new(move |conn, object, lookup| {
        let db = db.clone();
        Box::pin(io(async move {
            match lookup {
                Lookup::Definition => db.object_definition(&conn, &object).await,
                Lookup::Call => db.call_template(&conn, &object).await,
            }
        }))
    })
}

/// Tells apart objects that share a name, such as overloaded functions.
fn object_id(object: &ObjectInfo) -> String {
    let ObjectInfo {
        schema,
        kind,
        name,
        detail,
    } = object;
    let id = format!("object-{schema}-{}-{name}", kind.plural());
    if detail.is_empty() {
        id
    } else {
        format!("{id}({detail})")
    }
}

/// The groups the user has opened.
type OpenGroups = HashSet<(String, ObjectKind)>;

/// The collection a document engine's index belongs to, from its detail (`on users`).
fn index_collection(object: &ObjectInfo) -> Option<&str> {
    (object.kind == ObjectKind::Index)
        .then(|| object.detail.strip_prefix("on "))
        .flatten()
}

/// The visible lines of a SQL database's tree, for the tests. See [`flatten_tree`].
#[cfg(test)]
fn flatten(
    tables: &[TableInfo],
    objects: &[ObjectInfo],
    filter: &str,
    collapsed: &HashSet<String>,
    open_groups: &OpenGroups,
    expanded: &HashMap<TableKey, Columns>,
) -> Vec<Row> {
    flatten_tree(
        tables,
        objects,
        filter,
        collapsed,
        open_groups,
        expanded,
        None,
    )
}

/// The visible lines, in order. A filter searches names across every schema, so matches
/// stay visible even in a collapsed schema or group.
///
/// `open_indexes` is set for a document engine: its indexes then sit in an "Indexes"
/// group under their expanded collection, after the sampled fields, rather than in the
/// database's own groups. The filter matches collections there, not their indexes.
fn flatten_tree(
    tables: &[TableInfo],
    objects: &[ObjectInfo],
    filter: &str,
    collapsed: &HashSet<String>,
    open_groups: &OpenGroups,
    expanded: &HashMap<TableKey, Columns>,
    open_indexes: Option<&HashSet<TableKey>>,
) -> Vec<Row> {
    let filter = filter.trim().to_lowercase();
    let matches = |name: &str| name.to_lowercase().contains(&filter);
    let all_objects = objects;
    let tables: Vec<&TableInfo> = tables.iter().filter(|t| matches(&t.name)).collect();
    let nested = |o: &ObjectInfo| open_indexes.is_some() && index_collection(o).is_some();
    let objects: Vec<&ObjectInfo> = objects
        .iter()
        .filter(|o| !nested(o) && matches(&o.name))
        .collect();
    let schemas: BTreeSet<&str> = tables
        .iter()
        .map(|t| t.schema.as_str())
        .chain(objects.iter().map(|o| o.schema.as_str()))
        .collect();
    let mut rows = Vec::new();
    for schema in schemas {
        let in_schema: Vec<&&TableInfo> = tables.iter().filter(|t| t.schema == schema).collect();
        let is_collapsed = filter.is_empty() && collapsed.contains(schema);
        rows.push(Row::Schema {
            name: schema.to_owned(),
            tables: in_schema.len(),
            collapsed: is_collapsed,
        });
        if is_collapsed {
            continue;
        }
        for table in in_schema {
            let key = TableKey {
                schema: table.schema.clone(),
                table: table.name.clone(),
            };
            let columns = expanded.get(&key);
            rows.push(Row::Table {
                key: key.clone(),
                is_view: table.kind.to_uppercase().contains("VIEW"),
                expanded: columns.is_some(),
            });
            let (loading, failed) = match open_indexes {
                Some(_) => ("Sampling fields…", "Could not sample fields."),
                None => ("Loading columns…", "Could not load columns."),
            };
            match columns {
                None => {}
                Some(Columns::Loading) => rows.push(Row::Note(loading)),
                Some(Columns::Failed) => rows.push(Row::Note(failed)),
                Some(Columns::Loaded(list)) => {
                    rows.extend(list.iter().map(|c| Row::Column {
                        name: c.name.clone(),
                        data_type: c.data_type.clone(),
                    }));
                }
            }
            if let (Some(open_indexes), Some(_)) = (open_indexes, columns) {
                let indexes: Vec<&ObjectInfo> = all_objects
                    .iter()
                    .filter(|o| o.schema == schema && index_collection(o) == Some(&table.name))
                    .collect();
                if !indexes.is_empty() {
                    let open = open_indexes.contains(&key);
                    rows.push(Row::Indexes {
                        key,
                        count: indexes.len(),
                        open,
                    });
                    if open {
                        rows.extend(indexes.into_iter().map(|o| Row::Index(o.clone())));
                    }
                }
            }
        }
        let mut groups: BTreeMap<ObjectKind, Vec<&ObjectInfo>> = BTreeMap::new();
        for object in objects.iter().filter(|o| o.schema == schema) {
            groups.entry(object.kind).or_default().push(object);
        }
        for (kind, list) in groups {
            let open = !filter.is_empty() || open_groups.contains(&(schema.to_owned(), kind));
            rows.push(Row::Group {
                schema: schema.to_owned(),
                kind,
                count: list.len(),
                open,
            });
            if open {
                rows.extend(list.iter().map(|o| Row::Object((*o).clone())));
            }
        }
    }
    rows
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Load {
    Idle,
    Loading,
    Ready,
    Failed,
}

pub enum SchemaEvent {
    /// Show rows from a table using this SQL.
    Preview(String),
    /// Put this SQL in the editor without running it, such as a procedure's definition.
    Insert(String),
    /// Looking something up failed; this says what went wrong.
    Failed(String),
    /// Show this text to read, not to run, such as a document engine's index or view
    /// definition, under this title.
    Show { title: String, text: String },
    /// Add or remove this table from the connection's visual Schema Map.
    ToggleMap(TableRef),
    /// The connection's table list finished loading.
    TablesLoaded(Vec<TableInfo>),
}

pub struct SchemaPanel {
    db: Arc<Db>,
    names: SchemaNames,
    connection: Option<Connection>,
    pub(crate) load: Load,
    /// The table list load whose result is still to show; an earlier one's is dropped.
    pub(crate) loading: u64,
    /// Likewise for the definition or call a click asked for.
    looking_up: u64,
    pub(crate) tables: Vec<TableInfo>,
    pub(crate) objects: Vec<ObjectInfo>,
    collapsed: HashSet<String>,
    open_groups: OpenGroups,
    pub(crate) expanded: HashMap<TableKey, Columns>,
    /// Document engines: the collections whose "Indexes" group is open.
    pub(crate) open_indexes: HashSet<TableKey>,
    /// Tables currently placed on this connection's visual Schema Map.
    mapped_tables: HashSet<TableRef>,
    /// Whether the connection tab is currently showing the Schema Map view.
    map_mode: bool,
    filter: Entity<InputState>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    /// The row arrow keys act on.
    cursor: Option<Target>,
    pub(crate) fetch: FetchSql,
    _filter_subscription: Subscription,
    _focus_subscriptions: [Subscription; 2],
}

impl EventEmitter<SchemaEvent> for SchemaPanel {}

impl SchemaPanel {
    pub fn new(
        db: Arc<Db>,
        names: SchemaNames,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter objects"));
        let _filter_subscription = cx.subscribe(&filter, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        // The cursor only shows while the tree has the keys.
        let focus = cx.focus_handle();
        let _focus_subscriptions = [
            cx.on_focus(&focus, window, |_, _, cx| cx.notify()),
            cx.on_blur(&focus, window, |_, _, cx| cx.notify()),
        ];
        Self {
            fetch: fetch_from(db.clone()),
            db,
            names,
            connection: None,
            load: Load::Idle,
            loading: 0,
            looking_up: 0,
            tables: Vec::new(),
            objects: Vec::new(),
            collapsed: HashSet::new(),
            open_groups: HashSet::new(),
            expanded: HashMap::new(),
            open_indexes: HashSet::new(),
            mapped_tables: HashSet::new(),
            map_mode: false,
            filter,
            scroll: UniformListScrollHandle::new(),
            focus,
            cursor: None,
            _filter_subscription,
            _focus_subscriptions,
        }
    }

    /// Shows the tables of `connection`, or nothing for `None`.
    pub fn set_connection(&mut self, connection: Option<Connection>, cx: &mut Context<Self>) {
        self.connection = connection;
        self.tables.clear();
        self.objects.clear();
        self.names.borrow_mut().clear();
        self.collapsed.clear();
        self.open_groups.clear();
        self.open_indexes.clear();
        self.cursor = None;
        self.load = Load::Idle;
        self.refresh(cx);
    }

    /// Reloads the table list and forgets any loaded columns.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.expanded.clear();
        self.loading += 1;
        let load = self.loading;
        cx.notify();
        let Some(conn) = self.connection.clone() else {
            return;
        };
        self.load = Load::Loading;
        let db = self.db.clone();
        cx.spawn(async move |this, cx| {
            let result = io(async move {
                let tables = db.list_tables(&conn).await?;
                // Autocomplete is a nicety: the table list still shows without it.
                let columns = db.list_column_names(&conn).await.unwrap_or_default();
                let objects = db.list_objects(&conn).await.unwrap_or_default();
                Ok((tables, columns, objects))
            })
            .await;
            this.update(cx, |this, cx| this.finish_loading(load, result, cx))
                .ok();
        })
        .detach();
    }

    /// Shows what load `load` found. Each connection change or refresh starts a new load,
    /// so an earlier one, even of the same connection, must not replace its result.
    pub(crate) fn finish_loading(
        &mut self,
        load: u64,
        result: anyhow::Result<(Vec<TableInfo>, Vec<String>, Vec<ObjectInfo>)>,
        cx: &mut Context<Self>,
    ) {
        if load != self.loading {
            return;
        }
        match result {
            Ok((tables, columns, objects)) => {
                let names = tables
                    .iter()
                    .map(|t| (t.schema.clone(), t.name.clone()))
                    .collect();
                self.names.borrow_mut().set(names, columns);
                self.tables = tables.clone();
                self.objects = objects;
                self.load = Load::Ready;
                cx.emit(SchemaEvent::TablesLoaded(tables));
            }
            Err(_) => {
                self.tables.clear();
                self.objects.clear();
                self.load = Load::Failed;
            }
        }
        cx.notify();
    }

    /// Drops the definition or call still loading, as when the editor has changed.
    pub fn forget_lookup(&mut self) {
        self.looking_up += 1;
    }

    /// Updates which tables show the "on Schema Map" marker beside them.
    pub(crate) fn set_mapped_tables(&mut self, mapped: HashSet<TableRef>, cx: &mut Context<Self>) {
        if self.mapped_tables != mapped {
            self.mapped_tables = mapped;
            cx.notify();
        }
    }

    /// Shows the `+` map toggle permanently beside every table while Schema Map mode is active.
    pub(crate) fn set_map_mode(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.map_mode != active {
            self.map_mode = active;
            cx.notify();
        }
    }

    /// Whether the connection is a document or key-value engine, such as MongoDB or
    /// DynamoDB, whose tree nests indexes under collections or tables and samples their
    /// fields.
    fn is_document(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|c| c.adapter.family() != Family::Sql)
    }

    /// Results can arrive after the user has moved to another connection.
    fn is_showing(&self, name: &str) -> bool {
        self.connection.as_ref().is_some_and(|c| c.name == name)
    }

    /// A filter shows every match whatever is closed, so nothing folds while one is set:
    /// the change would only show up, unasked, once the filter is cleared.
    fn is_filtering(&self, cx: &App) -> bool {
        !self.filter_text(cx).trim().is_empty()
    }

    fn toggle_schema(&mut self, schema: &str, cx: &mut Context<Self>) {
        if self.is_filtering(cx) {
            return;
        }
        if !self.collapsed.remove(schema) {
            self.collapsed.insert(schema.to_owned());
        }
        cx.notify();
    }

    fn toggle_group(&mut self, schema: String, kind: ObjectKind, cx: &mut Context<Self>) {
        if self.is_filtering(cx) {
            return;
        }
        let key = (schema, kind);
        if !self.open_groups.remove(&key) {
            self.open_groups.insert(key);
        }
        cx.notify();
    }

    fn toggle_table(&mut self, key: TableKey, cx: &mut Context<Self>) {
        cx.notify();
        if self.expanded.remove(&key).is_some() {
            return;
        }
        self.load_columns(key, cx);
    }

    /// Samples a collection's fields again, as its documents may have changed.
    fn resample(&mut self, key: TableKey, cx: &mut Context<Self>) {
        cx.notify();
        self.load_columns(key, cx);
    }

    fn toggle_indexes(&mut self, key: TableKey, cx: &mut Context<Self>) {
        if !self.open_indexes.remove(&key) {
            self.open_indexes.insert(key);
        }
        cx.notify();
    }

    /// Loads a table's columns, or samples a collection's fields, and shows them under it.
    fn load_columns(&mut self, key: TableKey, cx: &mut Context<Self>) {
        let Some(conn) = self.connection.clone() else {
            return;
        };
        self.expanded.insert(key.clone(), Columns::Loading);
        let db = self.db.clone();
        let name = conn.name.clone();
        cx.spawn(async move |this, cx| {
            let target = key.clone();
            let result = io(async move {
                db.describe_table(&conn, Some(&target.schema), &target.table)
                    .await
            })
            .await;
            this.update(cx, |this, cx| {
                // Collapsed meanwhile, or already shown by a later load.
                if !this.is_showing(&name)
                    || !matches!(this.expanded.get(&key), Some(Columns::Loading))
                {
                    return;
                }
                if let Ok(columns) = &result {
                    let names = columns.iter().map(|c| c.name.clone());
                    this.names.borrow_mut().add_columns(names);
                }
                let columns = result.map_or(Columns::Failed, Columns::Loaded);
                this.expanded.insert(key, columns);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn preview(&mut self, key: &TableKey, cx: &mut Context<Self>) {
        if let Some(conn) = &self.connection {
            let sql = conn.adapter.preview_query(&key.schema, &key.table);
            cx.emit(SchemaEvent::Preview(sql));
        }
    }

    /// Fetches the definition of `object`, or a call of it, for the editor.
    fn look_up(&mut self, object: ObjectInfo, lookup: Lookup, cx: &mut Context<Self>) {
        let Some(conn) = self.connection.clone() else {
            return;
        };
        let name = conn.name.clone();
        let what = match lookup {
            Lookup::Definition => format!("Could not show the definition of {}", object.name),
            Lookup::Call => format!("Could not write a call of {}", object.name),
        };
        // A document engine's definition is shell text to read: shown beside the
        // results, so the editor keeps what was typed.
        let show_title =
            (self.is_document() && lookup == Lookup::Definition).then(|| match object.kind {
                ObjectKind::Index => format!("Index {} {}", object.name, object.detail),
                ObjectKind::View => format!("View {}", object.name),
                _ => object.name.clone(),
            });
        let fetch = (self.fetch)(conn, object, lookup);
        self.looking_up += 1;
        let id = self.looking_up;
        cx.spawn(async move |this, cx| {
            let result = fetch.await;
            this.update(cx, |this, cx| {
                // The user may have clicked something else, or typed, since.
                if !this.is_showing(&name) || this.looking_up != id {
                    return;
                }
                cx.emit(match (result, show_title) {
                    (Ok(text), Some(title)) => SchemaEvent::Show { title, text },
                    (Ok(sql), None) => SchemaEvent::Insert(sql),
                    (Err(e), _) => SchemaEvent::Failed(format!("{what}: {e:#}")),
                });
            })
            .ok();
        })
        .detach();
    }

    /// The right-click menu of a function or procedure.
    fn routine_menu(
        &self,
        object: &ObjectInfo,
        cx: &Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static + use<>
    {
        let this = cx.entity().downgrade();
        let object = object.clone();
        move |menu, _, _| {
            let item = |label: &'static str, lookup: Lookup| {
                let (this, object) = (this.clone(), object.clone());
                PopupMenuItem::new(label).on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| this.look_up(object.clone(), lookup, cx))
                        .ok();
                })
            };
            let call = match object.kind {
                ObjectKind::Procedure => "Insert CALL",
                _ => "Insert SELECT",
            };
            menu.item(item("Show definition", Lookup::Definition))
                .item(item(call, Lookup::Call))
        }
    }

    /// The right-click menu of a document engine's collection or view.
    fn collection_menu(
        &self,
        key: &TableKey,
        is_view: bool,
        cx: &Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static + use<>
    {
        let this = cx.entity().downgrade();
        let key = key.clone();
        let show = match self.connection.as_ref().map(|c| c.adapter.family()) {
            // PartiQL has no LIMIT: as many items as a run shows.
            Some(Family::KeyValue) => "Show items",
            _ => "Show first 100 documents",
        };
        move |menu, _, _| {
            let item =
                |label: &'static str, action: fn(&mut Self, TableKey, &mut Context<Self>)| {
                    let (this, key) = (this.clone(), key.clone());
                    PopupMenuItem::new(label).on_click(move |_, _, cx| {
                        this.update(cx, |this, cx| action(this, key.clone(), cx))
                            .ok();
                    })
                };
            let menu = menu
                .item(item(show, |this, key, cx| this.preview(&key, cx)))
                .item(item("Resample fields", Self::resample));
            if is_view {
                menu.item(item("Show definition", |this, key, cx| {
                    let view = ObjectInfo {
                        schema: key.schema,
                        kind: ObjectKind::View,
                        name: key.table,
                        detail: String::new(),
                    };
                    this.look_up(view, Lookup::Definition, cx);
                }))
            } else {
                menu
            }
        }
    }

    fn filter_text(&self, cx: &App) -> String {
        self.filter.read(cx).value().to_string()
    }

    /// The visible lines, top to bottom.
    fn rows(&self, cx: &App) -> Vec<Row> {
        flatten_tree(
            &self.tables,
            &self.objects,
            &self.filter_text(cx),
            &self.collapsed,
            &self.open_groups,
            &self.expanded,
            self.is_document().then_some(&self.open_indexes),
        )
    }

    #[cfg(test)]
    pub(crate) fn cursor_name(&self) -> Option<String> {
        Some(match self.cursor.as_ref()? {
            Target::Schema(name) => name.clone(),
            Target::Table(key) => key.table.clone(),
            Target::Group(_, kind) => kind.plural().to_owned(),
            Target::Object(object) => object.name.clone(),
            Target::Indexes(key) => format!("{} indexes", key.table),
        })
    }

    /// The row under the cursor, if it is still showing.
    fn cursor_row(&self, cx: &App) -> Option<Row> {
        let cursor = self.cursor.as_ref()?;
        self.rows(cx)
            .into_iter()
            .find(|row| row.target().as_ref() == Some(cursor))
    }

    fn is_cursor(&self, row: &Row, window: &Window) -> bool {
        self.cursor.is_some() && row.target() == self.cursor && self.focus.is_focused(window)
    }

    /// A clicked row takes the cursor, and the tree takes the keys.
    fn take_cursor(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        self.cursor = Some(target);
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Puts the cursor on `target` and brings it into view.
    fn set_cursor(&mut self, target: Target, cx: &mut Context<Self>) {
        let index = self
            .rows(cx)
            .iter()
            .position(|row| row.target().as_ref() == Some(&target));
        if let Some(index) = index {
            self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        }
        self.cursor = Some(target);
        cx.notify();
    }

    fn move_cursor(&mut self, delta: isize, cx: &mut Context<Self>) {
        let mut stops: Vec<Target> = self.rows(cx).iter().filter_map(Row::target).collect();
        let current = self
            .cursor
            .as_ref()
            .and_then(|cursor| stops.iter().position(|stop| stop == cursor));
        if let Some(next) = tree_nav::step(stops.len(), current, delta) {
            self.set_cursor(stops.swap_remove(next), cx);
        }
    }

    /// Left arrow: closes what is open, otherwise jumps to the schema above.
    fn collapse_cursor(&mut self, cx: &mut Context<Self>) {
        let can_close = !self.is_filtering(cx);
        match self.cursor_row(cx) {
            Some(Row::Schema {
                name,
                collapsed: false,
                ..
            }) if can_close => self.toggle_schema(&name, cx),
            Some(Row::Group {
                schema,
                kind,
                open: true,
                ..
            }) if can_close => self.toggle_group(schema, kind, cx),
            Some(Row::Table {
                key,
                expanded: true,
                ..
            }) => self.toggle_table(key, cx),
            Some(Row::Indexes {
                key, open: true, ..
            }) => self.toggle_indexes(key, cx),
            Some(Row::Indexes { key, .. }) => self.set_cursor(Target::Table(key), cx),
            Some(Row::Index(object)) => {
                if let Some(table) = index_collection(&object) {
                    let key = TableKey {
                        schema: object.schema.clone(),
                        table: table.to_owned(),
                    };
                    self.set_cursor(Target::Indexes(key), cx);
                }
            }
            Some(Row::Table { key, .. }) => self.set_cursor(Target::Schema(key.schema), cx),
            Some(Row::Group { schema, .. }) => self.set_cursor(Target::Schema(schema), cx),
            Some(Row::Object(object)) => {
                self.set_cursor(Target::Group(object.schema, object.kind), cx)
            }
            _ => {}
        }
    }

    /// Right arrow: opens what is closed; on an open schema, moves into it.
    fn expand_cursor(&mut self, cx: &mut Context<Self>) {
        match self.cursor_row(cx) {
            Some(Row::Schema {
                name,
                collapsed: true,
                ..
            }) => self.toggle_schema(&name, cx),
            Some(Row::Schema { .. }) => self.move_cursor(1, cx),
            Some(Row::Table {
                key,
                expanded: false,
                ..
            }) => self.toggle_table(key, cx),
            Some(Row::Group {
                schema,
                kind,
                open: false,
                ..
            }) => self.toggle_group(schema, kind, cx),
            Some(Row::Indexes {
                key, open: false, ..
            }) => self.toggle_indexes(key, cx),
            _ => {}
        }
    }

    /// Enter: shows a table's rows or an object's definition, and opens or closes
    /// anything else.
    fn open_cursor(&mut self, cx: &mut Context<Self>) {
        match self.cursor_row(cx) {
            Some(Row::Schema { name, .. }) => self.toggle_schema(&name, cx),
            Some(Row::Table { key, .. }) => self.preview(&key, cx),
            Some(Row::Group { schema, kind, .. }) => self.toggle_group(schema, kind, cx),
            Some(Row::Object(object) | Row::Index(object)) => {
                self.look_up(object, Lookup::Definition, cx)
            }
            Some(Row::Indexes { key, .. }) => self.toggle_indexes(key, cx),
            _ => {}
        }
    }

    fn render_row(&self, row: &Row, is_cursor: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (muted, hover, radius) = (theme.muted_foreground, theme.accent, theme.radius);
        let border = if is_cursor {
            theme.ring
        } else {
            transparent_black()
        };
        let line = || {
            h_flex()
                .h(px(ROW_HEIGHT))
                .gap_1p5()
                .pr_1()
                .border_1()
                .border_color(border)
                .rounded(radius)
                .overflow_hidden()
        };
        let chevron = |open: bool| {
            let name = if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            };
            Icon::new(name).xsmall().text_color(muted)
        };
        match row.clone() {
            Row::Schema {
                name,
                tables,
                collapsed,
            } => line()
                .id(SharedString::from(format!("schema-{name}")))
                .test_support()
                .pl_1()
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .child(chevron(!collapsed))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .font_medium()
                        .child(name.clone()),
                )
                .child(count_pill(tables, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.take_cursor(Target::Schema(name.clone()), window, cx);
                    this.toggle_schema(&name, cx);
                }))
                .into_any_element(),
            Row::Table {
                key,
                is_view,
                expanded,
            } => {
                let id = format!("table-{}-{}", key.schema, key.table);
                let group = SharedString::from(format!("row-{id}"));
                let preview_key = key.clone();
                let map_ref = TableRef::new(key.schema.clone(), key.table.clone());
                let on_map = self.mapped_tables.contains(&map_ref);
                let map_key_for_btn = key.clone();
                let map_ref_for_btn = map_ref.clone();
                let view = ObjectInfo {
                    schema: key.schema.clone(),
                    kind: ObjectKind::View,
                    name: key.table.clone(),
                    detail: String::new(),
                };
                let view_key = key.clone();
                let icon = if is_view { VIEW_ICON } else { TABLE_ICON };
                let menu = self
                    .is_document()
                    .then(|| self.collection_menu(&key, is_view, cx));
                let el = line()
                    .id(SharedString::from(id.clone()))
                    .test_support()
                    .group(group.clone())
                    .pl(px(14.))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .child(chevron(expanded))
                    .child(Icon::default().data(icon).xsmall().text_color(muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .child(key.table.clone()),
                    )
                    .when(is_view, |el| {
                        el.child(div().text_xs().text_color(muted).child("view"))
                    })
                    .child(
                        h_flex()
                            .flex_none()
                            .when(!on_map && !self.map_mode, |el| {
                                el.invisible().group_hover(group.clone(), |s| s.visible())
                            })
                            .child({
                                let button = Button::new(SharedString::from(format!("map-{id}")))
                                    .cursor_pointer()
                                    .xsmall()
                                    .tooltip(if on_map {
                                        "Remove from Database map"
                                    } else {
                                        "Add to Database map"
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        let target = Target::Table(map_key_for_btn.clone());
                                        this.take_cursor(target, window, cx);
                                        cx.emit(SchemaEvent::ToggleMap(map_ref_for_btn.clone()));
                                    }));
                                if on_map {
                                    button
                                        .ghost()
                                        .icon(Icon::new(IconName::Check).text_color(theme.primary))
                                } else if self.map_mode {
                                    button.outline().label("Add to map")
                                } else {
                                    button.ghost().icon(IconName::Plus)
                                }
                            }),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .invisible()
                            .group_hover(group, |s| s.visible())
                            .when(is_view, |el| {
                                el.child(
                                    Button::new(SharedString::from(format!("definition-{id}")))
                                        .cursor_pointer()
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::FileText)
                                        .tooltip("Show the definition")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            let target = Target::Table(view_key.clone());
                                            this.take_cursor(target, window, cx);
                                            this.look_up(view.clone(), Lookup::Definition, cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new(SharedString::from(format!("preview-{id}")))
                                    .cursor_pointer()
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Play)
                                    .tooltip("Show the first 100 rows")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        let target = Target::Table(preview_key.clone());
                                        this.take_cursor(target, window, cx);
                                        this.preview(&preview_key, cx);
                                    })),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.take_cursor(Target::Table(key.clone()), window, cx);
                        this.toggle_table(key.clone(), cx);
                    }));
                match menu {
                    Some(menu) => el.context_menu(menu).into_any_element(),
                    None => el.into_any_element(),
                }
            }
            Row::Column { name, data_type } => line()
                .pl(px(50.))
                .child(div().flex_1().min_w_0().truncate().text_xs().child(name))
                .child(
                    div()
                        .max_w(px(90.))
                        .truncate()
                        .text_xs()
                        .text_color(muted)
                        .child(data_type),
                )
                .into_any_element(),
            Row::Group {
                schema,
                kind,
                count,
                open,
            } => line()
                .id(SharedString::from(format!(
                    "group-{schema}-{}",
                    kind.plural()
                )))
                .test_support()
                .pl(px(14.))
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .child(chevron(open))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .text_color(muted)
                        .child(kind.plural()),
                )
                .child(count_pill(count, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.take_cursor(Target::Group(schema.clone(), kind), window, cx);
                    this.toggle_group(schema.clone(), kind, cx);
                }))
                .into_any_element(),
            Row::Object(object) => {
                let el = line()
                    .pl(px(34.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .child(object.name.clone()),
                    )
                    .child(
                        div()
                            .max_w(px(120.))
                            .truncate()
                            .text_xs()
                            .text_color(muted)
                            .child(object.detail.clone()),
                    );
                // Kinds with no source, such as sequences, do nothing when clicked.
                if !object.kind.has_definition() {
                    return el.into_any_element();
                }
                let menu = object
                    .kind
                    .is_routine()
                    .then(|| self.routine_menu(&object, cx));
                let el = el
                    .id(SharedString::from(object_id(&object)))
                    .test_support()
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.take_cursor(Target::Object(object.clone()), window, cx);
                        this.look_up(object.clone(), Lookup::Definition, cx);
                    }));
                match menu {
                    Some(menu) => el.context_menu(menu).into_any_element(),
                    None => el.into_any_element(),
                }
            }
            Row::Indexes { key, count, open } => line()
                .id(SharedString::from(format!(
                    "indexes-{}-{}",
                    key.schema, key.table
                )))
                .test_support()
                .pl(px(34.))
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .child(chevron(open))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(muted)
                        .child("Indexes"),
                )
                .child(count_pill(count, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.take_cursor(Target::Indexes(key.clone()), window, cx);
                    this.toggle_indexes(key.clone(), cx);
                }))
                .into_any_element(),
            Row::Index(object) => line()
                .id(SharedString::from(object_id(&object)))
                .test_support()
                .pl(px(62.))
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .child(object.name.clone()),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.take_cursor(Target::Object(object.clone()), window, cx);
                    this.look_up(object.clone(), Lookup::Definition, cx);
                }))
                .into_any_element(),
            Row::Note(text) => line()
                .pl(px(50.))
                .text_xs()
                .text_color(muted)
                .child(text)
                .into_any_element(),
        }
    }
}

impl Render for SchemaPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let filter = self.filter_text(cx);
        let rows = Rc::new(self.rows(cx));
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let message = match self.load {
            Load::Idle => Some(""),
            Load::Loading if self.tables.is_empty() => Some("Loading…"),
            Load::Failed => Some("Could not load this database."),
            _ if rows.is_empty() && filter.trim().is_empty() => Some("Nothing here yet."),
            _ if rows.is_empty() => Some("Nothing matches."),
            _ => None,
        };
        v_flex()
            .size_full()
            .when(self.map_mode, |el| {
                el.child(
                    div()
                        .px_3()
                        .pt_2p5()
                        .pb_1()
                        .text_sm()
                        .font_semibold()
                        .text_color(theme.foreground)
                        .child("Database map"),
                )
            })
            .child(
                h_flex()
                    .p_2()
                    .gap_1()
                    .child(
                        Input::new(&self.filter)
                            .id("schema-filter")
                            .small()
                            .prefix(Icon::new(IconName::Search).xsmall().text_color(muted)),
                    )
                    .child(
                        Button::new("schema-refresh")
                            .cursor_pointer()
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .tooltip("Reload")
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
            )
            .child(match message {
                Some(text) => div()
                    .px_3()
                    .text_sm()
                    .text_color(muted)
                    .child(text)
                    .into_any_element(),
                None => {
                    let count = rows.len();
                    uniform_list(
                        "schema-rows",
                        count,
                        cx.processor(move |this, range: Range<usize>, window, cx| {
                            rows[range]
                                .iter()
                                .map(|row| this.render_row(row, this.is_cursor(row, window), cx))
                                .collect::<Vec<_>>()
                        }),
                    )
                    .track_focus(&self.focus)
                    .key_context(tree_nav::CONTEXT)
                    .on_action(cx.listener(|this, _: &TreeUp, _, cx| this.move_cursor(-1, cx)))
                    .on_action(cx.listener(|this, _: &TreeDown, _, cx| this.move_cursor(1, cx)))
                    .on_action(
                        cx.listener(|this, _: &TreeCollapse, _, cx| this.collapse_cursor(cx)),
                    )
                    .on_action(cx.listener(|this, _: &TreeExpand, _, cx| this.expand_cursor(cx)))
                    .on_action(cx.listener(|this, _: &TreeOpen, _, cx| this.open_cursor(cx)))
                    .px_1()
                    .flex_1()
                    .track_scroll(&self.scroll)
                    .into_any_element()
                }
            })
    }
}

/// How many tables or views a schema or group holds, in a small rounded badge.
fn count_pill(count: usize, cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .flex_none()
        .px_1p5()
        .rounded_full()
        .bg(theme.muted)
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(count.to_string())
}

#[cfg(test)]
mod tests {
    // No glob: gpui_kit's `test` macro would shadow the built-in `#[test]`.
    use super::{
        ColumnInfo, Columns, HashMap, HashSet, ObjectInfo, ObjectKind, Row, TableInfo, TableKey,
        flatten, flatten_tree,
    };

    fn plain_flatten(
        tables: &[TableInfo],
        filter: &str,
        collapsed: &HashSet<String>,
        expanded: &HashMap<TableKey, Columns>,
    ) -> Vec<Row> {
        flatten(tables, &[], filter, collapsed, &HashSet::new(), expanded)
    }

    fn object(schema: &str, kind: ObjectKind, name: &str) -> ObjectInfo {
        ObjectInfo {
            schema: schema.into(),
            kind,
            name: name.into(),
            detail: String::new(),
        }
    }

    fn table(schema: &str, name: &str, kind: &str) -> TableInfo {
        TableInfo {
            schema: schema.into(),
            name: name.into(),
            kind: kind.into(),
        }
    }

    fn sample() -> Vec<TableInfo> {
        vec![
            table("public", "orders", "BASE TABLE"),
            table("public", "users", "BASE TABLE"),
            table("reports", "daily", "VIEW"),
        ]
    }

    fn key(schema: &str, name: &str) -> TableKey {
        TableKey {
            schema: schema.into(),
            table: name.into(),
        }
    }

    fn names(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                Row::Schema { name, tables, .. } => format!("{name}({tables})"),
                Row::Table { key, .. } => key.table.clone(),
                Row::Column { name, .. } => format!("  {name}"),
                Row::Group { kind, count, .. } => format!("{}({count})", kind.plural()),
                Row::Object(object) => format!("  {}", object.name),
                Row::Indexes { count, .. } => format!("  Indexes({count})"),
                Row::Index(object) => format!("    {}", object.name),
                Row::Note(text) => format!("  {text}"),
            })
            .collect()
    }

    #[test]
    fn tables_are_grouped_by_schema() {
        let rows = plain_flatten(&sample(), "", &HashSet::new(), &HashMap::new());
        assert_eq!(
            names(&rows),
            ["public(2)", "orders", "users", "reports(1)", "daily"]
        );
    }

    #[test]
    fn views_are_marked() {
        let rows = plain_flatten(&sample(), "daily", &HashSet::new(), &HashMap::new());
        assert!(matches!(rows[1], Row::Table { is_view: true, .. }));
    }

    #[test]
    fn collapsed_schema_hides_its_tables() {
        let collapsed = HashSet::from(["public".to_string()]);
        let rows = plain_flatten(&sample(), "", &collapsed, &HashMap::new());
        assert_eq!(names(&rows), ["public(2)", "reports(1)", "daily"]);
    }

    #[test]
    fn filter_ignores_case_and_shows_matches_in_collapsed_schemas() {
        let collapsed = HashSet::from(["public".to_string()]);
        let rows = plain_flatten(&sample(), " USE ", &collapsed, &HashMap::new());
        assert_eq!(names(&rows), ["public(1)", "users"]);
    }

    #[test]
    fn expanded_table_lists_columns_or_status() {
        let columns = vec![ColumnInfo {
            name: "id".into(),
            data_type: "integer".into(),
            nullable: false,
        }];
        let expanded = HashMap::from([
            (key("public", "orders"), Columns::Loaded(columns)),
            (key("public", "users"), Columns::Loading),
        ]);
        let rows = plain_flatten(&sample(), "", &HashSet::new(), &expanded);
        assert_eq!(
            names(&rows),
            [
                "public(2)",
                "orders",
                "  id",
                "users",
                "  Loading columns…",
                "reports(1)",
                "daily"
            ]
        );
    }

    #[test]
    fn groups_follow_the_tables_and_start_closed() {
        let objects = [
            object("public", ObjectKind::Sequence, "ids"),
            object("public", ObjectKind::Function, "now2"),
        ];
        let rows = flatten(
            &sample(),
            &objects,
            "",
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
        );
        assert_eq!(
            names(&rows),
            [
                "public(2)",
                "orders",
                "users",
                "Functions(1)",
                "Sequences(1)",
                "reports(1)",
                "daily"
            ]
        );
    }

    #[test]
    fn an_open_group_lists_its_objects() {
        let objects = [object("public", ObjectKind::Function, "now2")];
        let open = HashSet::from([("public".to_string(), ObjectKind::Function)]);
        let rows = flatten(&[], &objects, "", &HashSet::new(), &open, &HashMap::new());
        assert_eq!(names(&rows), ["public(0)", "Functions(1)", "  now2"]);
    }

    #[test]
    fn the_filter_finds_objects_inside_closed_groups() {
        let objects = [
            object("public", ObjectKind::Function, "now2"),
            object("public", ObjectKind::Function, "other"),
        ];
        let rows = flatten(
            &sample(),
            &objects,
            "NOW",
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
        );
        assert_eq!(names(&rows), ["public(0)", "Functions(1)", "  now2"]);
    }

    #[test]
    fn a_collapsed_schema_hides_its_groups() {
        let objects = [object("public", ObjectKind::Function, "now2")];
        let collapsed = HashSet::from(["public".to_string()]);
        let rows = flatten(
            &sample(),
            &objects,
            "",
            &collapsed,
            &HashSet::new(),
            &HashMap::new(),
        );
        assert_eq!(names(&rows), ["public(2)", "reports(1)", "daily"]);
    }

    #[test]
    fn no_tables_means_no_rows() {
        assert!(plain_flatten(&[], "", &HashSet::new(), &HashMap::new()).is_empty());
    }

    fn index(database: &str, collection: &str, name: &str) -> ObjectInfo {
        ObjectInfo {
            schema: database.into(),
            kind: ObjectKind::Index,
            name: name.into(),
            detail: format!("on {collection}"),
        }
    }

    fn collections() -> Vec<TableInfo> {
        vec![
            table("app", "active_users", "VIEW"),
            table("app", "orders", "COLLECTION"),
            table("app", "users", "COLLECTION"),
        ]
    }

    fn mongo_indexes() -> Vec<ObjectInfo> {
        vec![
            index("app", "orders", "_id_"),
            index("app", "users", "_id_"),
            index("app", "users", "email_1"),
        ]
    }

    fn field(name: &str, data_type: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: data_type.into(),
            nullable: false,
        }
    }

    #[test]
    fn a_collection_lists_its_sampled_fields_then_its_indexes() {
        let expanded = HashMap::from([(
            key("app", "users"),
            Columns::Loaded(vec![field("_id", "int32"), field("email", "string|null")]),
        )]);
        let rows = flatten_tree(
            &collections(),
            &mongo_indexes(),
            "",
            &HashSet::new(),
            &HashSet::new(),
            &expanded,
            Some(&HashSet::new()),
        );
        // No database-level Indexes group: each collection holds its own.
        assert_eq!(
            names(&rows),
            [
                "app(3)",
                "active_users",
                "orders",
                "users",
                "  _id",
                "  email",
                "  Indexes(2)",
            ]
        );
        assert!(matches!(rows[1], Row::Table { is_view: true, .. }));
        assert!(matches!(rows[2], Row::Table { is_view: false, .. }));
    }

    #[test]
    fn an_open_indexes_group_lists_only_its_collections_indexes() {
        let expanded = HashMap::from([
            (key("app", "users"), Columns::Loading),
            (key("app", "orders"), Columns::Failed),
        ]);
        let open = HashSet::from([key("app", "users")]);
        let rows = flatten_tree(
            &collections(),
            &mongo_indexes(),
            "",
            &HashSet::new(),
            &HashSet::new(),
            &expanded,
            Some(&open),
        );
        assert_eq!(
            names(&rows),
            [
                "app(3)",
                "active_users",
                "orders",
                "  Could not sample fields.",
                "  Indexes(1)",
                "users",
                "  Sampling fields…",
                "  Indexes(2)",
                "    _id_",
                "    email_1",
            ]
        );
    }

    #[test]
    fn sql_indexes_stay_in_their_schema_group() {
        let objects = [index("public", "orders", "orders_pkey")];
        let rows = flatten(
            &sample(),
            &objects,
            "",
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
        );
        assert_eq!(
            names(&rows),
            [
                "public(2)",
                "orders",
                "users",
                "Indexes(1)",
                "reports(1)",
                "daily"
            ]
        );
    }
}
