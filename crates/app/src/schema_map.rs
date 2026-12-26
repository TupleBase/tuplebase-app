//! Interactive Database Map canvas: explore tables and relationships visually, pan & zoom
//! (including native macOS trackpad pinch-to-zoom), hover or click to spotlight color-coded
//! joins, drag cards, add/remove tables manually, or let an AI agent drive the map live via MCP.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::*;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tuplebase_core::config::Connection;
use tuplebase_core::db::{ColumnInfo, Db, ForeignKey, SchemaRelations, TableInfo};
use tuplebase_core::schema_map::{
    LayoutEdge, LayoutNode, MapRelation, MapTable, RelationSource, SchemaMap, SchemaMapStore,
    TableRef, UpdatedBy, layout_tables,
};

use crate::runtime::{blocking, io};

const MAP_ICON: &[u8] = include_bytes!("../../../assets/icons/network.svg");

/// Card dimensions in world-space pixels (at zoom = 1.0).
const CARD_WIDTH: f32 = 244.0;
const CARD_HEADER_H: f32 = 36.0;
const CARD_NOTE_H: f32 = 24.0;
const CARD_ROW_H: f32 = 25.0;
const CARD_FOOTER_H: f32 = 26.0;
const MAX_COLLAPSED_COLUMNS: usize = 6;

/// Limits for relationship menu batch actions and empty-state picker rows so huge schemas
/// stay fast and never flood the canvas.
const MAX_EXPAND_NEIGHBORS_BATCH: usize = 6;
const MAX_PICKER_ROWS: usize = 40;

const MIN_ZOOM: f32 = 0.35;
const MAX_ZOOM: f32 = 2.0;
const ZOOM_STEP: f32 = 0.15;
const DEFAULT_FIT_MAX_ZOOM: f32 = 1.05;
const EDGE_HIT_DISTANCE: f32 = 11.0;
/// Pointer movement below this threshold counts as a click (pin/unpin) rather than a drag.
const CLICK_THRESHOLD_PX: f32 = 4.0;

/// Events emitted by [`SchemaMapPanel`] up to [`ConnectionTab`].
pub(crate) enum SchemaMapEvent {
    /// The set of mapped tables changed; the left schema browser mirrors these markers.
    TablesChanged(HashSet<TableRef>),
    /// Zoom percentage changed (so the top toolbar readout updates without re-rendering on pan).
    ZoomChanged,
    /// Open the AI chat panel and optionally send a starter prompt.
    AskAgent(Option<String>),
}

#[derive(Clone)]
enum ColumnLoad {
    Loading,
    Loaded(Vec<ColumnInfo>),
    Failed,
}

#[derive(Clone)]
enum DragMode {
    Pan {
        start_mouse: Point<Pixels>,
        start_pan: (f32, f32),
        moved: bool,
    },
    Card {
        key: TableRef,
        start_mouse: Point<Pixels>,
        start_pos: (f32, f32),
        moved: bool,
    },
}

/// What the user is currently hovering inside the canvas.
#[derive(Clone, Debug, PartialEq, Eq)]
enum HoverTarget {
    Table(TableRef),
    Column { table: TableRef, column: String },
    Edge(usize),
}

/// One color assignment for a join column and its matching arrows + partner columns.
#[derive(Clone, Copy)]
struct JoinColor {
    stroke: Hsla,
    row_bg: Hsla,
    row_fg: Hsla,
}

/// Harmonized join palette matching TupleBase Light and Dark themes (gold, teal/cyan,
/// sky blue, emerald, violet).
fn join_color(slot: usize, dark: bool) -> JoinColor {
    let idx = slot % 5;
    if dark {
        match idx {
            0 => JoinColor {
                stroke: rgb(0xF0B072).into(),
                row_bg: Hsla::from(rgb(0xF0B072)).opacity(0.28),
                row_fg: rgb(0xFFE3C2).into(),
            },
            1 => JoinColor {
                stroke: rgb(0x3BC3D6).into(),
                row_bg: Hsla::from(rgb(0x3BC3D6)).opacity(0.26),
                row_fg: rgb(0xB8F3FA).into(),
            },
            2 => JoinColor {
                stroke: rgb(0x7AB4F5).into(),
                row_bg: Hsla::from(rgb(0x7AB4F5)).opacity(0.26),
                row_fg: rgb(0xCEE4FF).into(),
            },
            3 => JoinColor {
                stroke: rgb(0x8FD19E).into(),
                row_bg: Hsla::from(rgb(0x8FD19E)).opacity(0.25),
                row_fg: rgb(0xD0F5D8).into(),
            },
            _ => JoinColor {
                stroke: rgb(0xC3A6FF).into(),
                row_bg: Hsla::from(rgb(0xC3A6FF)).opacity(0.26),
                row_fg: rgb(0xE6D8FF).into(),
            },
        }
    } else {
        match idx {
            0 => JoinColor {
                stroke: rgb(0xD4941E).into(),
                row_bg: rgb(0xF7CF64).into(),
                row_fg: rgb(0x0C1D21).into(),
            },
            1 => JoinColor {
                stroke: rgb(0x0B7285).into(),
                row_bg: rgb(0x2B95A8).into(),
                row_fg: rgb(0xFFFFFF).into(),
            },
            2 => JoinColor {
                stroke: rgb(0x2563EB).into(),
                row_bg: rgb(0x4F94F8).into(),
                row_fg: rgb(0xFFFFFF).into(),
            },
            3 => JoinColor {
                stroke: rgb(0x2A7A4B).into(),
                row_bg: rgb(0x4CA873).into(),
                row_fg: rgb(0xFFFFFF).into(),
            },
            _ => JoinColor {
                stroke: rgb(0x7B4FC4).into(),
                row_bg: rgb(0x9670DB).into(),
                row_fg: rgb(0xFFFFFF).into(),
            },
        }
    }
}

/// Direction of a catalog foreign key relative to a table on the canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelationDir {
    /// This table references `target` (`this.col -> target.col`, parent on the left).
    Outgoing,
    /// `target` references this table (`target.col -> this.col`, child on the right).
    Incoming,
}

/// One direct foreign-key neighbor of a table, for the interactive `+N` relationship menu.
#[derive(Clone, Debug)]
struct NeighborLink {
    target: TableRef,
    dir: RelationDir,
    local_col: String,
    remote_col: String,
}

/// Pre-indexed database catalog metadata built once per connection so `render()` stays O(1)
/// even on schemas with thousands of tables and foreign keys.
#[derive(Default)]
struct CatalogIndex {
    pks_by_table: HashMap<TableRef, HashSet<String>>,
    fk_cols_by_table: HashMap<TableRef, HashSet<String>>,
    /// Direct FK neighbor links for each table (deduplicated per `(target, dir, local_col)`),
    /// ordered by direction then target connectivity.
    links_by_table: HashMap<TableRef, Vec<NeighborLink>>,
}

impl CatalogIndex {
    fn build(rels: &SchemaRelations) -> Self {
        let mut pks_by_table: HashMap<TableRef, HashSet<String>> = HashMap::new();
        for pk in &rels.primary_keys {
            pks_by_table
                .entry(TableRef::new(pk.schema.clone(), pk.table.clone()))
                .or_default()
                .insert(pk.column.to_ascii_lowercase());
        }

        let mut fk_cols_by_table: HashMap<TableRef, HashSet<String>> = HashMap::new();
        let mut raw_links: HashMap<TableRef, Vec<NeighborLink>> = HashMap::new();
        let mut degree_by_table: HashMap<TableRef, usize> = HashMap::new();

        for fk in &rels.foreign_keys {
            let from = TableRef::new(fk.from_schema.clone(), fk.from_table.clone());
            let to = TableRef::new(fk.to_schema.clone(), fk.to_table.clone());
            fk_cols_by_table
                .entry(from.clone())
                .or_default()
                .insert(fk.from_column.to_ascii_lowercase());
            *degree_by_table.entry(from.clone()).or_default() += 1;
            *degree_by_table.entry(to.clone()).or_default() += 1;
            if from != to {
                raw_links
                    .entry(from.clone())
                    .or_default()
                    .push(NeighborLink {
                        target: to.clone(),
                        dir: RelationDir::Outgoing,
                        local_col: fk.from_column.clone(),
                        remote_col: fk.to_column.clone(),
                    });
                raw_links.entry(to).or_default().push(NeighborLink {
                    target: from,
                    dir: RelationDir::Incoming,
                    local_col: fk.to_column.clone(),
                    remote_col: fk.from_column.clone(),
                });
            }
        }

        let links_by_table = raw_links
            .into_iter()
            .map(|(k, mut list)| {
                list.sort_by(|a, b| {
                    let da = degree_by_table.get(&a.target).copied().unwrap_or(0);
                    let db = degree_by_table.get(&b.target).copied().unwrap_or(0);
                    (a.dir != RelationDir::Outgoing)
                        .cmp(&(b.dir != RelationDir::Outgoing))
                        .then_with(|| db.cmp(&da))
                        .then_with(|| a.target.cmp(&b.target))
                        .then_with(|| a.local_col.cmp(&b.local_col))
                });
                let mut seen = HashSet::new();
                list.retain(|link| {
                    seen.insert((
                        link.target.clone(),
                        link.dir == RelationDir::Outgoing,
                        link.local_col.clone(),
                    ))
                });
                (k, list)
            })
            .collect();

        Self {
            pks_by_table,
            fk_cols_by_table,
            links_by_table,
        }
    }
}

/// Precomputed per-card display data so pan/zoom/pinch frames perform zero column sorting
/// or string formatting.
struct CardCache {
    visible_cols: Vec<CachedColumn>,
    total_cols: usize,
    world_height: f32,
    /// Lowercased column name -> Y center offset from the card's top edge (at zoom = 1.0).
    col_y_offsets: HashMap<String, f32>,
    unmapped_neighbors: usize,
}

struct CachedColumn {
    name: SharedString,
    lower_name: String,
    compact_type: SharedString,
    is_pk: bool,
    is_highlighted: bool,
}

/// Spotlight state derived from the active hover or pinned selection.
struct Spotlight {
    active: bool,
    tables: HashSet<TableRef>,
    /// Edge index -> color slot for highlighted edges.
    edges: HashMap<usize, usize>,
    /// `(table, lowercased_column)` -> color slot for tinted join rows.
    columns: HashMap<(TableRef, String), usize>,
}

/// Precomputed screen-space geometry for one rendered edge, shared between painting and
/// pointer hit-testing.
#[derive(Clone)]
struct EdgeGeometry {
    index: usize,
    source: RelationSource,
    start: (f32, f32),
    ctrl1: (f32, f32),
    ctrl2: (f32, f32),
    end: (f32, f32),
    color_slot: Option<usize>,
    dimmed: bool,
}

pub(crate) struct SchemaMapPanel {
    db: Arc<Db>,
    connection: Option<Connection>,
    /// The persisted and agent-synced schema map state.
    map: SchemaMap,
    /// Last revision written by this panel or applied from disk.
    applied_revision: u64,
    /// Known tables in the connection (fed from the schema panel / database).
    known_tables: Vec<TableInfo>,
    /// Database catalog primary keys and foreign keys for this connection.
    catalog_relations: SchemaRelations,
    catalog_index: CatalogIndex,
    catalog_loaded: bool,
    catalog_loading: bool,
    /// Columns loaded lazily for each mapped table.
    columns: HashMap<TableRef, ColumnLoad>,
    /// Tables whose full column list is expanded beyond `MAX_COLLAPSED_COLUMNS`.
    expanded_cards: HashSet<TableRef>,
    /// Cached card layout & formatted columns, rebuilt only on data changes.
    card_cache: HashMap<TableRef, CardCache>,
    /// Search input for the empty-state table picker.
    picker_filter: Entity<InputState>,
    _picker_subscription: Subscription,
    /// Viewport pan offset in screen pixels (relative to the canvas top-left).
    pan: (f32, f32),
    /// Viewport scale factor (`1.0` = 100%).
    zoom: f32,
    /// Fit viewport to content once the canvas has been measured.
    pending_fit: bool,
    /// Re-run automatic layout once in-flight column fetches finish so real card heights
    /// never overlap.
    relayout_after_columns: bool,
    /// Active drag (either panning the canvas or moving a card).
    drag: Option<DragMode>,
    /// Pinned table spotlight (set on card click or agent `focus`, cleared on empty click).
    selected: Option<TableRef>,
    /// Current hover target for live preview & bottom inspector bar.
    hover: Option<HoverTarget>,
    /// Last measured canvas bounds in window coordinates.
    canvas_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Cached edge curves in canvas-local coordinates for O(E) hover hit-testing.
    last_edges: Rc<Cell<Option<Vec<EdgeGeometry>>>>,
}

impl EventEmitter<SchemaMapEvent> for SchemaMapPanel {}

impl SchemaMapPanel {
    pub(crate) fn new(db: Arc<Db>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let picker_filter =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search tables to start…"));
        let _picker_subscription = cx.subscribe(&picker_filter, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        Self {
            db,
            connection: None,
            map: SchemaMap::default(),
            applied_revision: 0,
            known_tables: Vec::new(),
            catalog_relations: SchemaRelations::default(),
            catalog_index: CatalogIndex::default(),
            catalog_loaded: false,
            catalog_loading: false,
            columns: HashMap::new(),
            expanded_cards: HashSet::new(),
            card_cache: HashMap::new(),
            picker_filter,
            _picker_subscription,
            pan: (64.0, 64.0),
            zoom: 1.0,
            pending_fit: false,
            relayout_after_columns: false,
            drag: None,
            selected: None,
            hover: None,
            canvas_bounds: Rc::new(Cell::new(Bounds::default())),
            last_edges: Rc::new(Cell::new(None)),
        }
    }

    /// Binds this panel to `conn`, loads any persisted map from disk, and fetches the
    /// database's catalog foreign keys and primary keys off the UI thread (A1).
    pub(crate) fn set_connection(&mut self, conn: Connection, cx: &mut Context<Self>) {
        let same = self
            .connection
            .as_ref()
            .is_some_and(|c| c.name == conn.name);
        self.connection = Some(conn.clone());
        if !same {
            self.columns.clear();
            self.expanded_cards.clear();
            self.card_cache.clear();
            self.catalog_relations = SchemaRelations::default();
            self.catalog_index = CatalogIndex::default();
            self.catalog_loaded = false;
            self.selected = None;
            self.hover = None;
            self.drag = None;
        }
        self.load_persisted_map(&conn.name, cx);
        self.load_catalog_relations(conn, cx);
    }

    pub(crate) fn set_known_tables(&mut self, tables: Vec<TableInfo>, cx: &mut Context<Self>) {
        self.known_tables = tables;
        cx.notify();
    }

    pub(crate) fn mapped_table_keys(&self) -> HashSet<TableRef> {
        self.map.table_keys()
    }

    pub(crate) fn table_count(&self) -> usize {
        self.map.tables.len()
    }

    pub(crate) fn applied_revision(&self) -> u64 {
        self.applied_revision
    }

    /// Rebuilds the cached card metadata (visible columns, heights, column Y offsets,
    /// unmapped neighbor counts). Called only when tables, columns, expansion, or catalog
    /// metadata change — never during pan, zoom, pinch, or hover.
    fn rebuild_card_cache(&mut self) {
        let present = self.map.table_keys();
        let mut map_rel_cols: HashMap<TableRef, HashSet<String>> = HashMap::new();
        for rel in &self.map.relations {
            map_rel_cols
                .entry(rel.from_ref())
                .or_default()
                .insert(rel.from_column.to_ascii_lowercase());
            map_rel_cols
                .entry(rel.to_ref())
                .or_default()
                .insert(rel.to_column.to_ascii_lowercase());
        }

        self.card_cache.clear();
        for table in &self.map.tables {
            let key = table.key();
            let pks = self.catalog_index.pks_by_table.get(&key);
            let fk_cols = self.catalog_index.fk_cols_by_table.get(&key);
            let rel_cols = map_rel_cols.get(&key);
            let highlights: HashSet<String> = table
                .highlight_columns
                .iter()
                .map(|c| c.to_ascii_lowercase())
                .collect();

            let (visible_cols, total_cols) = match self.columns.get(&key) {
                Some(ColumnLoad::Loaded(all)) => {
                    let total = all.len();
                    let show_all =
                        total <= MAX_COLLAPSED_COLUMNS || self.expanded_cards.contains(&key);
                    let to_cached = |col: &ColumnInfo| {
                        let lower_name = col.name.to_ascii_lowercase();
                        let is_pk = pks.is_some_and(|set| set.contains(&lower_name));
                        let is_highlighted = highlights.contains(&lower_name);
                        CachedColumn {
                            name: SharedString::from(col.name.clone()),
                            lower_name,
                            compact_type: SharedString::from(compact_type(&col.data_type)),
                            is_pk,
                            is_highlighted,
                        }
                    };
                    if show_all {
                        (all.iter().map(to_cached).collect(), total)
                    } else {
                        let mut important = Vec::new();
                        let mut regular = Vec::new();
                        for col in all {
                            let cached = to_cached(col);
                            let is_key = cached.is_pk
                                || cached.is_highlighted
                                || fk_cols.is_some_and(|s| s.contains(&cached.lower_name))
                                || rel_cols.is_some_and(|s| s.contains(&cached.lower_name));
                            if is_key {
                                important.push(cached);
                            } else {
                                regular.push(cached);
                            }
                        }
                        let remaining = MAX_COLLAPSED_COLUMNS.saturating_sub(important.len());
                        important.extend(regular.into_iter().take(remaining));
                        (important, total)
                    }
                }
                _ => (Vec::new(), 0),
            };

            let note_h = if table.note.is_some() {
                CARD_NOTE_H
            } else {
                0.0
            };
            let rows = match self.columns.get(&key) {
                Some(ColumnLoad::Loaded(_)) => visible_cols.len().max(1),
                _ => 3,
            };
            let footer_h = if total_cols > MAX_COLLAPSED_COLUMNS {
                CARD_FOOTER_H
            } else {
                0.0
            };
            let world_height = CARD_HEADER_H + note_h + (rows as f32) * CARD_ROW_H + footer_h;

            let mut col_y_offsets = HashMap::with_capacity(visible_cols.len());
            for (ix, col) in visible_cols.iter().enumerate() {
                col_y_offsets.insert(
                    col.lower_name.clone(),
                    CARD_HEADER_H + note_h + (ix as f32 + 0.5) * CARD_ROW_H,
                );
            }

            let unmapped_neighbors = self
                .catalog_index
                .links_by_table
                .get(&key)
                .map(|list| {
                    list.iter()
                        .filter(|link| !present.contains(&link.target))
                        .map(|link| &link.target)
                        .collect::<HashSet<_>>()
                        .len()
                })
                .unwrap_or(0);

            self.card_cache.insert(
                key,
                CardCache {
                    visible_cols,
                    total_cols,
                    world_height,
                    col_y_offsets,
                    unmapped_neighbors,
                },
            );
        }
    }

    fn card_world_height(&self, key: &TableRef) -> f32 {
        self.card_cache
            .get(key)
            .map(|c| c.world_height)
            .unwrap_or(CARD_HEADER_H + 3.0 * CARD_ROW_H)
    }

    fn column_world_y(&self, table: &MapTable, key: &TableRef, column_name: &str) -> f32 {
        let top = table.y.unwrap_or(0.0);
        let offset = self
            .card_cache
            .get(key)
            .and_then(|c| c.col_y_offsets.get(&column_name.to_ascii_lowercase()))
            .copied()
            .unwrap_or(CARD_HEADER_H * 0.5);
        top + offset
    }

    /// Applies an external update (for example from an AI agent calling `show_schema_map`).
    /// Returns `true` when the map changed.
    pub(crate) fn apply_external_map(
        &mut self,
        incoming: SchemaMap,
        cx: &mut Context<Self>,
    ) -> bool {
        if incoming.revision <= self.applied_revision {
            return false;
        }
        self.applied_revision = incoming.revision;
        let had_tables: HashSet<TableRef> = self.map.table_keys();
        self.selected = incoming.focus.clone();
        self.map = incoming;
        self.hover = None;
        self.drag = None;

        if self.catalog_loaded {
            self.sync_catalog_fks_into_map();
        }
        self.rebuild_card_cache();
        let needs_full_layout = self
            .map
            .tables
            .iter()
            .any(|t| t.x.is_none() || t.y.is_none())
            || self.map.table_keys() != had_tables;
        if needs_full_layout {
            self.run_auto_layout(false);
        }
        self.pending_fit = true;
        self.ensure_columns_loaded(cx);
        self.emit_tables_changed(cx);
        cx.notify();
        true
    }

    /// Toggles `key` on or off the map (called from the left schema browser).
    pub(crate) fn toggle_table(&mut self, key: TableRef, cx: &mut Context<Self>) {
        if self.map.contains(&key) {
            self.remove_table(&key, cx);
        } else {
            self.add_tables(vec![key], cx);
        }
    }

    /// Adds one or more tables to the map, attaches any catalog FKs between mapped
    /// tables, lays out unpositioned cards cleanly, and saves.
    pub(crate) fn add_tables(&mut self, keys: Vec<TableRef>, cx: &mut Context<Self>) {
        let mut added_any = false;
        let was_empty = self.map.is_empty();
        for key in keys {
            if !self.map.contains(&key) {
                self.map.tables.push(MapTable::new(key.schema, key.table));
                added_any = true;
            }
        }
        if !added_any {
            return;
        }
        if self.catalog_loaded {
            self.sync_catalog_fks_into_map();
        }
        self.rebuild_card_cache();
        if was_empty || self.map.tables.iter().all(|t| t.x.is_none()) {
            self.run_auto_layout(true);
            self.pending_fit = true;
        } else {
            self.place_unpositioned_cards();
        }
        self.ensure_columns_loaded(cx);
        self.persist_app_change(cx);
        self.emit_tables_changed(cx);
        cx.notify();
    }

    pub(crate) fn remove_table(&mut self, key: &TableRef, cx: &mut Context<Self>) {
        let before = self.map.tables.len();
        self.map
            .tables
            .retain(|t| !(t.schema == key.schema && t.table == key.table));
        if self.map.tables.len() == before {
            return;
        }
        if self.map.focus.as_ref() == Some(key) {
            self.map.focus = None;
        }
        if self.selected.as_ref() == Some(key) {
            self.selected = None;
        }
        let present = self.map.table_keys();
        self.map
            .relations
            .retain(|r| present.contains(&r.from_ref()) && present.contains(&r.to_ref()));
        if self.map.is_empty() {
            self.map.title = None;
            self.map.summary = None;
        }
        if matches!(&self.hover, Some(HoverTarget::Table(t)) if t == key)
            || matches!(&self.hover, Some(HoverTarget::Column { table, .. }) if table == key)
        {
            self.hover = None;
        }
        self.rebuild_card_cache();
        self.persist_app_change(cx);
        self.emit_tables_changed(cx);
        cx.notify();
    }

    /// Adds one related table right beside `anchor` — to the left when `dir` is `Outgoing`
    /// (parent table referenced by `anchor`), or to the right when `dir` is `Incoming`
    /// (child table referencing `anchor`) — avoiding overlap with existing cards.
    fn add_related_table(
        &mut self,
        anchor: &TableRef,
        target: TableRef,
        dir: RelationDir,
        cx: &mut Context<Self>,
    ) {
        if self.map.contains(&target) {
            self.selected = Some(target);
            cx.notify();
            return;
        }
        let anchor_pos = self
            .map
            .tables
            .iter()
            .find(|t| t.key() == *anchor)
            .and_then(|t| Some((t.x?, t.y?)));
        let mut table = MapTable::new(target.schema.clone(), target.table.clone());
        if let Some((ax, ay)) = anchor_pos {
            let x = match dir {
                RelationDir::Outgoing => ax - (CARD_WIDTH + 96.0),
                RelationDir::Incoming => ax + (CARD_WIDTH + 96.0),
            };
            let y = self.find_free_y_in_column(x, ay);
            table.x = Some(x);
            table.y = Some(y);
        }
        self.map.tables.push(table);
        if self.catalog_loaded {
            self.sync_catalog_fks_into_map();
        }
        self.selected = Some(target);
        self.rebuild_card_cache();
        self.ensure_columns_loaded(cx);
        self.persist_app_change(cx);
        self.emit_tables_changed(cx);
        cx.notify();
    }

    /// Picks a Y coordinate near `preferred_y` that doesn't collide with any card near `x`.
    fn find_free_y_in_column(&self, x: f32, preferred_y: f32) -> f32 {
        let mut y = preferred_y;
        let est_h = CARD_HEADER_H + 5.0 * CARD_ROW_H;
        for _ in 0..32 {
            let overlaps = self.map.tables.iter().any(|t| {
                let (Some(tx), Some(ty)) = (t.x, t.y) else {
                    return false;
                };
                if (tx - x).abs() > CARD_WIDTH * 0.8 {
                    return false;
                }
                let th = self.card_world_height(&t.key());
                y < ty + th + 24.0 && y + est_h + 24.0 > ty
            });
            if !overlaps {
                return y;
            }
            y += est_h + 32.0;
        }
        y
    }

    /// Adds up to `MAX_EXPAND_NEIGHBORS_BATCH` direct FK neighbors of `key`, placing parents
    /// to the left and children to the right.
    pub(crate) fn expand_neighbors(&mut self, key: &TableRef, cx: &mut Context<Self>) {
        let present = self.map.table_keys();
        let mut seen = HashSet::new();
        let batch: Vec<(TableRef, RelationDir)> = self
            .catalog_index
            .links_by_table
            .get(key)
            .map(|list| {
                list.iter()
                    .filter(|link| {
                        !present.contains(&link.target) && seen.insert(link.target.clone())
                    })
                    .take(MAX_EXPAND_NEIGHBORS_BATCH)
                    .map(|link| (link.target.clone(), link.dir))
                    .collect()
            })
            .unwrap_or_default();
        for (target, dir) in batch {
            self.add_related_table(key, target, dir, cx);
        }
    }

    /// Unmapped direct FK links touching `key`, for the card's interactive `+N` menu.
    fn unmapped_links_for(&self, key: &TableRef) -> Vec<NeighborLink> {
        let present = self.map.table_keys();
        self.catalog_index
            .links_by_table
            .get(key)
            .map(|list| {
                list.iter()
                    .filter(|link| !present.contains(&link.target))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn clear(&mut self, cx: &mut Context<Self>) {
        self.clear_map(cx);
    }

    pub(crate) fn auto_layout_and_fit(&mut self, cx: &mut Context<Self>) {
        self.run_auto_layout(true);
        self.fit_to_view();
        self.persist_app_change(cx);
        cx.emit(SchemaMapEvent::ZoomChanged);
        cx.notify();
    }

    pub(crate) fn fit(&mut self, cx: &mut Context<Self>) {
        self.fit_to_view();
        cx.emit(SchemaMapEvent::ZoomChanged);
        cx.notify();
    }

    pub(crate) fn zoom_in(&mut self, cx: &mut Context<Self>) {
        self.zoom_by(ZOOM_STEP, cx);
    }

    pub(crate) fn zoom_out(&mut self, cx: &mut Context<Self>) {
        self.zoom_by(-ZOOM_STEP, cx);
    }

    pub(crate) fn zoom_percent(&self) -> i32 {
        (self.zoom * 100.0).round() as i32
    }

    fn clear_map(&mut self, cx: &mut Context<Self>) {
        if self.map.is_empty() && self.map.title.is_none() {
            return;
        }
        self.map.tables.clear();
        self.map.relations.clear();
        self.map.title = None;
        self.map.summary = None;
        self.map.focus = None;
        self.selected = None;
        self.hover = None;
        self.drag = None;
        self.card_cache.clear();
        self.persist_app_change(cx);
        self.emit_tables_changed(cx);
        cx.notify();
    }

    fn emit_tables_changed(&self, cx: &mut Context<Self>) {
        cx.emit(SchemaMapEvent::TablesChanged(self.map.table_keys()));
    }

    fn load_persisted_map(&mut self, conn_name: &str, cx: &mut Context<Self>) {
        let name = conn_name.to_owned();
        cx.spawn(async move |this, cx| {
            let lookup = name.clone();
            let loaded = blocking(move || Ok(SchemaMapStore::load()?.maps.remove(&lookup))).await;
            this.update(cx, |this, cx| {
                if this.connection.as_ref().map(|c| c.name.as_str()) != Some(name.as_str()) {
                    return;
                }
                if let Ok(Some(map)) = loaded
                    && map.revision > this.applied_revision
                {
                    this.applied_revision = map.revision;
                    this.selected = map.focus.clone();
                    this.map = map;
                    if this.catalog_loaded {
                        this.sync_catalog_fks_into_map();
                    }
                    this.rebuild_card_cache();
                    if this
                        .map
                        .tables
                        .iter()
                        .any(|t| t.x.is_none() || t.y.is_none())
                    {
                        this.run_auto_layout(false);
                    }
                    this.pending_fit = !this.map.is_empty();
                    this.ensure_columns_loaded(cx);
                    this.emit_tables_changed(cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn load_catalog_relations(&mut self, conn: Connection, cx: &mut Context<Self>) {
        if self.catalog_loading {
            return;
        }
        self.catalog_loading = true;
        let db = self.db.clone();
        let name = conn.name.clone();
        cx.spawn(async move |this, cx| {
            let result = io(async move { db.list_relationships(&conn).await }).await;
            this.update(cx, |this, cx| {
                this.catalog_loading = false;
                if this.connection.as_ref().map(|c| c.name.as_str()) != Some(name.as_str()) {
                    return;
                }
                if let Ok(rels) = result {
                    this.catalog_index = CatalogIndex::build(&rels);
                    this.catalog_relations = rels;
                    this.catalog_loaded = true;
                    let added = this.sync_catalog_fks_into_map();
                    this.rebuild_card_cache();
                    if added
                        && this
                            .map
                            .tables
                            .iter()
                            .all(|t| t.x.is_none() || t.y.is_none())
                    {
                        this.run_auto_layout(true);
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn ensure_columns_loaded(&mut self, cx: &mut Context<Self>) {
        let Some(conn) = self.connection.clone() else {
            return;
        };
        let to_load: Vec<TableRef> = self
            .map
            .tables
            .iter()
            .map(MapTable::key)
            .filter(|key| !self.columns.contains_key(key))
            .collect();
        for key in to_load {
            self.columns.insert(key.clone(), ColumnLoad::Loading);
            let db = self.db.clone();
            let conn = conn.clone();
            let name = conn.name.clone();
            cx.spawn(async move |this, cx| {
                let target = key.clone();
                let result = io(async move {
                    db.describe_table(&conn, Some(&target.schema), &target.table)
                        .await
                })
                .await;
                this.update(cx, |this, cx| {
                    if this.connection.as_ref().map(|c| c.name.as_str()) != Some(name.as_str()) {
                        return;
                    }
                    let state = match result {
                        Ok(cols) => ColumnLoad::Loaded(cols),
                        Err(_) => ColumnLoad::Failed,
                    };
                    this.columns.insert(key, state);
                    this.rebuild_card_cache();
                    let still_loading =
                        this.map.tables.iter().any(|t| {
                            matches!(this.columns.get(&t.key()), Some(ColumnLoad::Loading))
                        });
                    if this.relayout_after_columns && !still_loading {
                        this.relayout_after_columns = false;
                        this.run_auto_layout(true);
                        this.pending_fit = true;
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
    }

    fn sync_catalog_fks_into_map(&mut self) -> bool {
        let present = self.map.table_keys();
        let before = self.map.relations.len();
        let fk_rels: Vec<MapRelation> = self
            .catalog_relations
            .foreign_keys
            .iter()
            .filter(|fk| {
                present.contains(&TableRef::new(
                    fk.from_schema.clone(),
                    fk.from_table.clone(),
                )) && present.contains(&TableRef::new(fk.to_schema.clone(), fk.to_table.clone()))
            })
            .map(fk_to_relation)
            .collect();
        self.map.merge_relations(fk_rels);
        self.map.relations.len() != before
    }

    fn persist_app_change(&mut self, cx: &mut Context<Self>) {
        let Some(conn_name) = self.connection.as_ref().map(|c| c.name.clone()) else {
            return;
        };
        self.map.revision = self.map.revision.saturating_add(1);
        self.map.updated_by = UpdatedBy::App;
        self.applied_revision = self.map.revision;
        let snapshot = self.map.clone();
        cx.spawn(async move |_, _| {
            let _ = blocking(move || {
                SchemaMapStore::update_connection(&conn_name, |stored| {
                    *stored = snapshot;
                })
                .map(|_| ())
            })
            .await;
        })
        .detach();
    }

    fn run_auto_layout(&mut self, force: bool) {
        if self.map.tables.is_empty() {
            return;
        }
        if !force
            && self
                .map
                .tables
                .iter()
                .all(|t| t.x.is_some() && t.y.is_some())
        {
            return;
        }
        let nodes: Vec<LayoutNode> = self
            .map
            .tables
            .iter()
            .map(|t| {
                let key = t.key();
                LayoutNode {
                    width: CARD_WIDTH,
                    height: self.card_world_height(&key),
                    is_focus: self.map.focus.as_ref() == Some(&key),
                    key,
                }
            })
            .collect();
        let edges: Vec<LayoutEdge> = self
            .map
            .relations
            .iter()
            .map(|r| LayoutEdge {
                from: r.from_ref(),
                to: r.to_ref(),
            })
            .collect();
        let positions = layout_tables(&nodes, &edges);
        for table in &mut self.map.tables {
            if let Some(&(x, y)) = positions.get(&table.key()) {
                table.x = Some(x);
                table.y = Some(y);
            }
        }
        self.relayout_after_columns = self
            .map
            .tables
            .iter()
            .any(|t| !matches!(self.columns.get(&t.key()), Some(ColumnLoad::Loaded(_))));
    }

    fn place_unpositioned_cards(&mut self) {
        let mut max_right = 0.0_f32;
        let mut min_y = f32::INFINITY;
        for t in &self.map.tables {
            if let (Some(x), Some(y)) = (t.x, t.y) {
                max_right = max_right.max(x + CARD_WIDTH);
                min_y = min_y.min(y);
            }
        }
        let mut next_y = if min_y.is_finite() { min_y } else { 0.0 };
        let start_x = if max_right > 0.0 {
            max_right + 84.0
        } else {
            0.0
        };
        let heights: Vec<f32> = self
            .map
            .tables
            .iter()
            .map(|t| self.card_world_height(&t.key()))
            .collect();
        for (table, height) in self.map.tables.iter_mut().zip(heights) {
            if table.x.is_none() || table.y.is_none() {
                table.x = Some(start_x);
                table.y = Some(next_y);
                next_y += height + 30.0;
            }
        }
    }

    fn fit_to_view(&mut self) {
        if self.map.tables.is_empty() {
            self.zoom = 1.0;
            self.pan = (64.0, 64.0);
            return;
        }
        let bounds = self.canvas_bounds.get();
        let view_w: f32 = bounds.size.width.into();
        let view_h: f32 = bounds.size.height.into();
        if view_w < 80.0 || view_h < 80.0 {
            return;
        }
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for table in &self.map.tables {
            let x = table.x.unwrap_or(0.0);
            let y = table.y.unwrap_or(0.0);
            let h = self.card_world_height(&table.key());
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x + CARD_WIDTH);
            max_y = max_y.max(y + h);
        }
        let content_w = (max_x - min_x).max(CARD_WIDTH);
        let content_h = (max_y - min_y).max(120.0);
        let pad_top = if self.map.title.is_some() || self.map.summary.is_some() {
            88.0
        } else {
            52.0
        };
        let pad_x = 64.0;
        let pad_bottom = 52.0;
        let avail_w = (view_w - pad_x * 2.0).max(120.0);
        let avail_h = (view_h - pad_top - pad_bottom).max(120.0);

        let zoom = (avail_w / content_w)
            .min(avail_h / content_h)
            .clamp(MIN_ZOOM, DEFAULT_FIT_MAX_ZOOM);
        let cx_world = (min_x + max_x) * 0.5;
        let cy_world = (min_y + max_y) * 0.5;
        let cx_screen = view_w * 0.5;
        let cy_screen = pad_top + avail_h * 0.5;

        self.zoom = zoom;
        self.pan = (cx_screen - cx_world * zoom, cy_screen - cy_world * zoom);
        self.pending_fit = false;
    }

    fn zoom_around(&mut self, new_zoom: f32, anchor_screen: (f32, f32)) -> bool {
        let old_pct = self.zoom_percent();
        let clamped = new_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        if (clamped - self.zoom).abs() < 0.0005 {
            return false;
        }
        let world_x = (anchor_screen.0 - self.pan.0) / self.zoom;
        let world_y = (anchor_screen.1 - self.pan.1) / self.zoom;
        self.zoom = clamped;
        self.pan = (
            anchor_screen.0 - world_x * clamped,
            anchor_screen.1 - world_y * clamped,
        );
        self.zoom_percent() != old_pct
    }

    fn zoom_by(&mut self, delta: f32, cx: &mut Context<Self>) {
        let bounds = self.canvas_bounds.get();
        let center = (
            f32::from(bounds.size.width) * 0.5,
            f32::from(bounds.size.height) * 0.5,
        );
        if self.zoom_around(self.zoom + delta, center) {
            cx.emit(SchemaMapEvent::ZoomChanged);
        }
        cx.notify();
    }

    /// Computes color-coded spotlight sets from the active hover target or pinned card.
    fn compute_spotlight(&self) -> Spotlight {
        let target = self
            .hover
            .clone()
            .or_else(|| self.selected.clone().map(HoverTarget::Table));
        let Some(target) = target else {
            return Spotlight {
                active: false,
                tables: HashSet::new(),
                edges: HashMap::new(),
                columns: HashMap::new(),
            };
        };

        let mut tables = HashSet::new();
        let mut edges = HashMap::new();
        let mut columns = HashMap::new();

        match target {
            HoverTarget::Table(focal) => {
                tables.insert(focal.clone());
                let mut col_slots: HashMap<String, usize> = HashMap::new();
                let focal_order: HashMap<&str, usize> = self
                    .card_cache
                    .get(&focal)
                    .map(|c| {
                        c.visible_cols
                            .iter()
                            .enumerate()
                            .map(|(i, col)| (col.lower_name.as_str(), i))
                            .collect()
                    })
                    .unwrap_or_default();

                let mut touching: Vec<(usize, String)> = Vec::new();
                for (ix, rel) in self.map.relations.iter().enumerate() {
                    let from = rel.from_ref();
                    let to = rel.to_ref();
                    if from == focal {
                        touching.push((ix, rel.from_column.to_ascii_lowercase()));
                    } else if to == focal {
                        touching.push((ix, rel.to_column.to_ascii_lowercase()));
                    }
                }
                touching.sort_by_key(|(ix, col)| {
                    (
                        focal_order.get(col.as_str()).copied().unwrap_or(usize::MAX),
                        *ix,
                    )
                });

                for (ix, focal_col) in touching {
                    let next_slot = col_slots.len();
                    let slot = *col_slots.entry(focal_col).or_insert(next_slot);
                    let rel = &self.map.relations[ix];
                    let from = rel.from_ref();
                    let to = rel.to_ref();
                    edges.insert(ix, slot);
                    tables.insert(from.clone());
                    tables.insert(to.clone());
                    columns.insert((from, rel.from_column.to_ascii_lowercase()), slot);
                    columns.insert((to, rel.to_column.to_ascii_lowercase()), slot);
                }
            }
            HoverTarget::Column { table, column } => {
                tables.insert(table.clone());
                columns.insert((table.clone(), column.to_ascii_lowercase()), 0);
                for (ix, rel) in self.map.relations.iter().enumerate() {
                    let from = rel.from_ref();
                    let to = rel.to_ref();
                    let touches = (from == table && rel.from_column.eq_ignore_ascii_case(&column))
                        || (to == table && rel.to_column.eq_ignore_ascii_case(&column));
                    if touches {
                        edges.insert(ix, 0);
                        tables.insert(from.clone());
                        tables.insert(to.clone());
                        columns.insert((from, rel.from_column.to_ascii_lowercase()), 0);
                        columns.insert((to, rel.to_column.to_ascii_lowercase()), 0);
                    }
                }
            }
            HoverTarget::Edge(ix) => {
                if let Some(rel) = self.map.relations.get(ix) {
                    let from = rel.from_ref();
                    let to = rel.to_ref();
                    edges.insert(ix, 0);
                    tables.insert(from.clone());
                    tables.insert(to.clone());
                    columns.insert((from, rel.from_column.to_ascii_lowercase()), 0);
                    columns.insert((to, rel.to_column.to_ascii_lowercase()), 0);
                }
            }
        }

        Spotlight {
            active: true,
            tables,
            edges,
            columns,
        }
    }

    fn compute_edges(&self, spotlight: &Spotlight) -> Vec<EdgeGeometry> {
        let table_by_key: HashMap<TableRef, &MapTable> =
            self.map.tables.iter().map(|t| (t.key(), t)).collect();
        let mut edges = Vec::with_capacity(self.map.relations.len());

        for (index, rel) in self.map.relations.iter().enumerate() {
            let from_key = rel.from_ref();
            let to_key = rel.to_ref();
            let (Some(from_t), Some(to_t)) =
                (table_by_key.get(&from_key), table_by_key.get(&to_key))
            else {
                continue;
            };
            let fx = from_t.x.unwrap_or(0.0);
            let fy_top = from_t.y.unwrap_or(0.0);
            let fh = self.card_world_height(&from_key);
            let tx = to_t.x.unwrap_or(0.0);
            let ty_top = to_t.y.unwrap_or(0.0);
            let th = self.card_world_height(&to_key);
            let fy = self.column_world_y(from_t, &from_key, &rel.from_column);
            let ty = self.column_world_y(to_t, &to_key, &rel.to_column);

            let is_self_loop = from_key == to_key;
            let (sx, sy, c1x, c1y, c2x, c2y, ex, ey) = if is_self_loop {
                let right = fx + CARD_WIDTH;
                let loop_out = 52.0;
                let end_y = if (ty - fy).abs() < 6.0 { fy + 18.0 } else { ty };
                (
                    right,
                    fy,
                    right + loop_out,
                    fy - 14.0,
                    right + loop_out,
                    end_y + 14.0,
                    right,
                    end_y,
                )
            } else {
                let from_cx = fx + CARD_WIDTH * 0.5;
                let to_cx = tx + CARD_WIDTH * 0.5;
                let horizontal_gap = (to_cx - from_cx).abs();
                let vertical_separated =
                    (fy_top + fh + 16.0 < ty_top) || (ty_top + th + 16.0 < fy_top);

                if horizontal_gap <= CARD_WIDTH * 0.65 && vertical_separated {
                    if ty_top > fy_top {
                        let start_x = from_cx;
                        let start_y = fy_top + fh;
                        let end_x = to_cx;
                        let end_y = ty_top;
                        let handle = ((end_y - start_y).abs() * 0.45).clamp(28.0, 96.0);
                        (
                            start_x,
                            start_y,
                            start_x,
                            start_y + handle,
                            end_x,
                            end_y - handle,
                            end_x,
                            end_y,
                        )
                    } else {
                        let start_x = from_cx;
                        let start_y = fy_top;
                        let end_x = to_cx;
                        let end_y = ty_top + th;
                        let handle = ((start_y - end_y).abs() * 0.45).clamp(28.0, 96.0);
                        (
                            start_x,
                            start_y,
                            start_x,
                            start_y - handle,
                            end_x,
                            end_y + handle,
                            end_x,
                            end_y,
                        )
                    }
                } else if horizontal_gap > CARD_WIDTH * 0.55 {
                    if to_cx >= from_cx {
                        let start_x = fx + CARD_WIDTH;
                        let end_x = tx;
                        let handle = ((end_x - start_x).abs() * 0.46).clamp(36.0, 130.0);
                        (
                            start_x,
                            fy,
                            start_x + handle,
                            fy,
                            end_x - handle,
                            ty,
                            end_x,
                            ty,
                        )
                    } else {
                        let start_x = fx;
                        let end_x = tx + CARD_WIDTH;
                        let handle = ((start_x - end_x).abs() * 0.46).clamp(36.0, 130.0);
                        (
                            start_x,
                            fy,
                            start_x - handle,
                            fy,
                            end_x + handle,
                            ty,
                            end_x,
                            ty,
                        )
                    }
                } else {
                    let start_x = fx + CARD_WIDTH;
                    let end_x = tx + CARD_WIDTH;
                    let bulge = start_x.max(end_x) + 60.0;
                    (start_x, fy, bulge, fy, bulge, ty, end_x, ty)
                }
            };

            let to_screen =
                |(wx, wy): (f32, f32)| (wx * self.zoom + self.pan.0, wy * self.zoom + self.pan.1);
            let color_slot = spotlight.edges.get(&index).copied();
            let dimmed = spotlight.active && color_slot.is_none();

            edges.push(EdgeGeometry {
                index,
                source: rel.source,
                start: to_screen((sx, sy)),
                ctrl1: to_screen((c1x, c1y)),
                ctrl2: to_screen((c2x, c2y)),
                end: to_screen((ex, ey)),
                color_slot,
                dimmed,
            });
        }
        edges
    }

    fn show_schema_prefix(&self) -> bool {
        let schemas: HashSet<&str> = self
            .map
            .tables
            .iter()
            .filter(|t| !t.schema.is_empty())
            .map(|t| t.schema.as_str())
            .collect();
        schemas.len() > 1
    }

    /// Renders the graph-paper grid and all relationship curves + arrowheads via direct
    /// GPU triangle batching (`Path::push_triangle`) — zero Lyon CPU tessellation and only
    /// a handful of GPU draw calls per frame for smooth 60–120 FPS panning and pinching.
    fn render_canvas_layer(&self, edges: Vec<EdgeGeometry>, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let dark = theme.is_dark();
        let grid_color = if dark {
            theme.border.opacity(0.32)
        } else {
            theme.border.opacity(0.5)
        };
        let neutral_fk = theme.muted_foreground.opacity(0.45);
        let neutral_inferred = theme.warning.opacity(0.6);
        let pan = self.pan;
        let zoom = self.zoom;
        let bounds_cell = self.canvas_bounds.clone();
        let edges_cache = self.last_edges.clone();
        edges_cache.set(Some(edges.clone()));

        canvas(
            move |bounds, _, _| {
                bounds_cell.set(bounds);
            },
            move |bounds, (), window, _| {
                let origin_x: f32 = bounds.origin.x.into();
                let origin_y: f32 = bounds.origin.y.into();
                let width: f32 = bounds.size.width.into();
                let height: f32 = bounds.size.height.into();

                // 1. Entire graph-paper grid batched into ONE single Path draw call.
                let step = (20.0 * zoom).clamp(16.0, 44.0);
                let start_x = pan.0.rem_euclid(step);
                let start_y = pan.1.rem_euclid(step);
                let mut grid = Path::new(bounds.origin);
                let mut x = start_x;
                while x < width {
                    let gx = origin_x + x;
                    push_rect(&mut grid, gx, origin_y, 1.0, height);
                    x += step;
                }
                let mut y = start_y;
                while y < height {
                    let gy = origin_y + y;
                    push_rect(&mut grid, origin_x, gy, width, 1.0);
                    y += step;
                }
                if !grid.vertices.is_empty() {
                    window.paint_path(grid, grid_color);
                }

                if edges.is_empty() {
                    return;
                }

                // 2. Batch edges into a tiny fixed set of Paths by visual layer & color so
                // dozens of curves paint in ~2–6 GPU draw calls with zero CPU tessellation.
                let mut dimmed_fk = Path::new(bounds.origin);
                let mut dimmed_inf = Path::new(bounds.origin);
                let mut normal_fk = Path::new(bounds.origin);
                let mut normal_inf = Path::new(bounds.origin);
                let mut spotlight_paths: [Option<Path<Pixels>>; 5] = [None, None, None, None, None];

                let dash_len = (6.0 * zoom).clamp(4.0, 9.0);
                let gap_len = (4.0 * zoom).clamp(3.0, 6.0);
                let arrow_len = (9.0 * zoom).clamp(6.0, 12.0);
                let arrow_half_w = (4.2 * zoom).clamp(2.8, 5.8);

                for edge in &edges {
                    // Skip curves completely outside the visible viewport.
                    let min_x = edge
                        .start
                        .0
                        .min(edge.ctrl1.0)
                        .min(edge.ctrl2.0)
                        .min(edge.end.0);
                    let max_x = edge
                        .start
                        .0
                        .max(edge.ctrl1.0)
                        .max(edge.ctrl2.0)
                        .max(edge.end.0);
                    let min_y = edge
                        .start
                        .1
                        .min(edge.ctrl1.1)
                        .min(edge.ctrl2.1)
                        .min(edge.end.1);
                    let max_y = edge
                        .start
                        .1
                        .max(edge.ctrl1.1)
                        .max(edge.ctrl2.1)
                        .max(edge.end.1);
                    if max_x < -20.0
                        || min_x > width + 20.0
                        || max_y < -20.0
                        || min_y > height + 20.0
                    {
                        continue;
                    }

                    let half_w = if edge.color_slot.is_some() {
                        (1.05 * zoom).clamp(0.85, 1.5)
                    } else {
                        (0.7 * zoom).clamp(0.55, 1.0)
                    };
                    let dashed = edge.source == RelationSource::Inferred;

                    let target = if let Some(slot) = edge.color_slot {
                        spotlight_paths[slot % 5].get_or_insert_with(|| Path::new(bounds.origin))
                    } else if edge.dimmed {
                        match edge.source {
                            RelationSource::ForeignKey => &mut dimmed_fk,
                            RelationSource::Inferred => &mut dimmed_inf,
                        }
                    } else {
                        match edge.source {
                            RelationSource::ForeignKey => &mut normal_fk,
                            RelationSource::Inferred => &mut normal_inf,
                        }
                    };

                    let shift = |(lx, ly): (f32, f32)| (origin_x + lx, origin_y + ly);
                    let p0 = shift(edge.start);
                    let p1 = shift(edge.ctrl1);
                    let p2 = shift(edge.ctrl2);
                    let p3 = shift(edge.end);

                    let (dir_x, dir_y) = end_tangent(p0, p1, p2, p3);
                    let curve_end = (
                        p3.0 - dir_x * (arrow_len * 0.72),
                        p3.1 - dir_y * (arrow_len * 0.72),
                    );
                    push_cubic_stroke(
                        target, p0, p1, p2, curve_end, half_w, dashed, dash_len, gap_len,
                    );
                    push_arrowhead(target, p3, (dir_x, dir_y), arrow_len, arrow_half_w);
                }

                if !dimmed_fk.vertices.is_empty() {
                    window.paint_path(dimmed_fk, neutral_fk.opacity(0.32));
                }
                if !dimmed_inf.vertices.is_empty() {
                    window.paint_path(dimmed_inf, neutral_inferred.opacity(0.32));
                }
                if !normal_fk.vertices.is_empty() {
                    window.paint_path(normal_fk, neutral_fk);
                }
                if !normal_inf.vertices.is_empty() {
                    window.paint_path(normal_inf, neutral_inferred);
                }
                for (slot, maybe_path) in spotlight_paths.into_iter().enumerate() {
                    if let Some(path) = maybe_path
                        && !path.vertices.is_empty()
                    {
                        window.paint_path(path, join_color(slot, dark).stroke);
                    }
                }
            },
        )
        .absolute()
        .inset_0()
        .size_full()
        .into_any_element()
    }

    fn render_table_card(
        &self,
        table: &MapTable,
        show_schema: bool,
        spotlight: &Spotlight,
        viewport: (f32, f32),
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let key = table.key();
        let wx = table.x.unwrap_or(0.0);
        let wy = table.y.unwrap_or(0.0);
        let sx = wx * self.zoom + self.pan.0;
        let sy = wy * self.zoom + self.pan.1;
        let width = CARD_WIDTH * self.zoom;
        let height = self.card_world_height(&key) * self.zoom;

        // Cull cards completely outside the visible canvas bounds (only when measured).
        if viewport.0 > 1.0
            && viewport.1 > 1.0
            && (sx + width < -24.0
                || sx > viewport.0 + 24.0
                || sy + height < -24.0
                || sy > viewport.1 + 24.0)
        {
            return None;
        }

        let theme = cx.theme();
        let dark = theme.is_dark();
        let is_focus = self.map.focus.as_ref() == Some(&key);
        let is_selected = self.selected.as_ref() == Some(&key);
        let is_active = if spotlight.active {
            spotlight.tables.contains(&key)
        } else {
            is_focus
        };
        let is_dimmed = spotlight.active && !is_active;

        let header_h = CARD_HEADER_H * self.zoom;
        let note_h = CARD_NOTE_H * self.zoom;
        let row_h = CARD_ROW_H * self.zoom;
        let footer_h = CARD_FOOTER_H * self.zoom;

        // Quantize font sizes to 0.5px steps so pinch-to-zoom doesn't re-rasterize brand-new
        // glyph atlases on every fractional pixel of zoom.
        let title_font = px(quantize_half((12.5 * self.zoom).clamp(9.0, 17.0)));
        let col_font = px(quantize_half((11.5 * self.zoom).clamp(8.5, 15.5)));
        let tiny_font = px(quantize_half((10.0 * self.zoom).clamp(7.5, 13.0)));
        let show_types = self.zoom >= 0.6;

        let (header_bg, header_fg, card_border) = if is_active {
            if dark {
                (
                    Hsla::from(rgb(0x0B7285)),
                    Hsla::from(rgb(0xFFFFFF)),
                    if is_selected {
                        theme.primary
                    } else {
                        Hsla::from(rgb(0x1C8B9E))
                    },
                )
            } else {
                (
                    Hsla::from(rgb(0x0C1D21)),
                    Hsla::from(rgb(0xFFFFFF)),
                    if is_selected {
                        Hsla::from(rgb(0x0C1D21))
                    } else {
                        Hsla::from(rgb(0x283A3F))
                    },
                )
            }
        } else {
            (theme.muted, theme.foreground, theme.border)
        };

        let cached = self.card_cache.get(&key);
        let total_cols = cached.map(|c| c.total_cols).unwrap_or(0);
        let visible_len = cached.map(|c| c.visible_cols.len()).unwrap_or(0);
        let expanded = self.expanded_cards.contains(&key);
        let hidden_count = total_cols.saturating_sub(visible_len);
        let unmapped_neighbors = cached.map(|c| c.unmapped_neighbors).unwrap_or(0);

        let id_base = format!("map-card-{}-{}", key.schema, key.table);
        let group_name = SharedString::from(format!("grp-{id_base}"));

        let drag_key = key.clone();
        let hover_key = key.clone();
        let click_key = key.clone();
        let remove_key = key.clone();
        let expand_key = key.clone();
        let toggle_cols_key = key.clone();
        let unmapped_links = if unmapped_neighbors > 0 {
            self.unmapped_links_for(&key)
        } else {
            Vec::new()
        };
        let this_weak = cx.entity().downgrade();

        let row_border = theme.border.opacity(0.65);

        let col_rows: Vec<AnyElement> = match self.columns.get(&key) {
            Some(ColumnLoad::Loading) | None => vec![
                h_flex()
                    .h(px(row_h))
                    .px(px(10.0 * self.zoom))
                    .gap_1p5()
                    .text_size(tiny_font)
                    .text_color(theme.muted_foreground)
                    .child(Spinner::new().xsmall())
                    .child("Loading…")
                    .into_any_element(),
            ],
            Some(ColumnLoad::Failed) => vec![
                div()
                    .h(px(row_h))
                    .px(px(10.0 * self.zoom))
                    .flex()
                    .items_center()
                    .text_size(tiny_font)
                    .text_color(theme.muted_foreground)
                    .child("Fields unavailable")
                    .into_any_element(),
            ],
            Some(ColumnLoad::Loaded(_)) if visible_len == 0 => vec![
                div()
                    .h(px(row_h))
                    .px(px(10.0 * self.zoom))
                    .flex()
                    .items_center()
                    .text_size(tiny_font)
                    .text_color(theme.muted_foreground)
                    .child("No fields")
                    .into_any_element(),
            ],
            Some(ColumnLoad::Loaded(_)) => cached
                .map(|c| c.visible_cols.as_slice())
                .unwrap_or(&[])
                .iter()
                .map(|col| {
                    let slot = spotlight
                        .columns
                        .get(&(key.clone(), col.lower_name.clone()))
                        .copied();
                    let col_table = key.clone();
                    let col_name = col.name.to_string();
                    let col_click_table = key.clone();

                    let (row_bg, text_color, type_color) = if let Some(slot) = slot {
                        let jc = join_color(slot, dark);
                        (Some(jc.row_bg), jc.row_fg, jc.row_fg.opacity(0.75))
                    } else if col.is_highlighted {
                        (
                            Some(theme.primary.opacity(0.1)),
                            theme.foreground,
                            theme.muted_foreground,
                        )
                    } else {
                        (None, theme.foreground, theme.muted_foreground.opacity(0.8))
                    };

                    h_flex()
                        .id(SharedString::from(format!("{id_base}-col-{}", col.name)))
                        .h(px(row_h))
                        .px(px(9.0 * self.zoom))
                        .gap(px(6.0 * self.zoom))
                        .items_center()
                        .border_b_1()
                        .border_color(row_border)
                        .when_some(row_bg, |el, bg| el.bg(bg))
                        .on_hover(cx.listener(move |this, hovered, _, cx| {
                            if this.drag.is_some() {
                                return;
                            }
                            if *hovered {
                                this.hover = Some(HoverTarget::Column {
                                    table: col_table.clone(),
                                    column: col_name.clone(),
                                });
                                cx.notify();
                            } else if matches!(
                                &this.hover,
                                Some(HoverTarget::Column { table, column })
                                if table == &col_table && column == &col_name
                            ) {
                                this.hover = Some(HoverTarget::Table(col_table.clone()));
                                cx.notify();
                            }
                        }))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_selected(&col_click_table, cx);
                            }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(theme.mono_font_family.clone())
                                .text_size(col_font)
                                .when(slot.is_some() || col.is_pk || col.is_highlighted, |el| {
                                    el.font_semibold()
                                })
                                .text_color(text_color)
                                .child(col.name.clone()),
                        )
                        .when(col.is_pk && slot.is_none(), |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .text_size(tiny_font)
                                    .font_semibold()
                                    .text_color(theme.warning)
                                    .child("PK"),
                            )
                        })
                        .when(show_types, |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .max_w(px(66.0 * self.zoom))
                                    .truncate()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_size(tiny_font)
                                    .text_color(type_color)
                                    .child(col.compact_type.clone()),
                            )
                        })
                        .into_any_element()
                })
                .collect(),
        };

        Some(
            v_flex()
                .id(SharedString::from(id_base.clone()))
                .test_support()
                .group(group_name.clone())
                .absolute()
                .left(px(sx))
                .top(px(sy))
                .w(px(width))
                .rounded_md()
                .border_1()
                .border_color(card_border)
                .bg(theme.background)
                .overflow_hidden()
                .when(is_dimmed, |el| el.opacity(0.38))
                .on_hover(cx.listener(move |this, hovered, _, cx| {
                    if this.drag.is_some() {
                        return;
                    }
                    if *hovered {
                        if !matches!(&this.hover, Some(HoverTarget::Column { table, .. }) if table == &hover_key)
                        {
                            this.hover = Some(HoverTarget::Table(hover_key.clone()));
                            cx.notify();
                        }
                    } else if matches!(&this.hover, Some(HoverTarget::Table(t)) if t == &hover_key)
                        || matches!(&this.hover, Some(HoverTarget::Column { table, .. }) if table == &hover_key)
                    {
                        this.hover = None;
                        cx.notify();
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_selected(&click_key, cx);
                    }),
                )
                // High-contrast header bar (drag to reposition, click to pin spotlight).
                .child(
                    h_flex()
                        .id(SharedString::from(format!("{id_base}-header")))
                        .h(px(header_h))
                        .px(px(9.0 * self.zoom))
                        .gap(px(5.0 * self.zoom))
                        .items_center()
                        .bg(header_bg)
                        .cursor_grab()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                if let Some(t) =
                                    this.map.tables.iter().find(|t| t.key() == drag_key)
                                {
                                    this.drag = Some(DragMode::Card {
                                        key: drag_key.clone(),
                                        start_mouse: event.position,
                                        start_pos: (t.x.unwrap_or(0.0), t.y.unwrap_or(0.0)),
                                        moved: false,
                                    });
                                    cx.notify();
                                }
                            }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(title_font)
                                .font_semibold()
                                .text_color(header_fg)
                                .child(key.display_name(show_schema)),
                        )
                        .child(
                            // Stop mouse-down propagation so clicking `+N` or `×` never
                            // starts dragging the card header underneath.
                            h_flex()
                                .flex_none()
                                .gap_1()
                                .items_center()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .when(unmapped_neighbors > 0, |el| {
                                    let links = unmapped_links.clone();
                                    let anchor = expand_key.clone();
                                    let this_weak = this_weak.clone();
                                    let batch = unmapped_neighbors.min(MAX_EXPAND_NEIGHBORS_BATCH);
                                    let batch_label = if unmapped_neighbors > MAX_EXPAND_NEIGHBORS_BATCH {
                                        format!("Add top {batch} of {unmapped_neighbors} related")
                                    } else {
                                        format!("Add all {batch} related")
                                    };
                                    el.child(
                                        div()
                                            .rounded_md()
                                            .bg(header_fg.opacity(0.14))
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "{id_base}-expand"
                                                )))
                                                .cursor_pointer()
                                                .ghost()
                                                .small()
                                                .text_color(header_fg)
                                                .icon(
                                                    Icon::new(IconName::Plus)
                                                        .small()
                                                        .text_color(header_fg),
                                                )
                                                .label(format!("{unmapped_neighbors}"))
                                                .tooltip("Add related tables")
                                                .dropdown_menu(move |mut menu, _, _| {
                                                    menu = menu.label("Add related table");
                                                    for link in &links {
                                                        let arrow = match link.dir {
                                                            RelationDir::Outgoing => "→",
                                                            RelationDir::Incoming => "←",
                                                        };
                                                        let target_name =
                                                            link.target.display_name(show_schema);
                                                        let item_label = format!(
                                                            "{arrow} {target_name}  ({} → {})",
                                                            link.local_col, link.remote_col
                                                        );
                                                        let (this_weak, anchor, target, dir) = (
                                                            this_weak.clone(),
                                                            anchor.clone(),
                                                            link.target.clone(),
                                                            link.dir,
                                                        );
                                                        menu = menu.item(
                                                            PopupMenuItem::new(item_label)
                                                                .on_click(move |_, _, cx| {
                                                                    this_weak
                                                                        .update(cx, |this, cx| {
                                                                            this.add_related_table(
                                                                                &anchor,
                                                                                target.clone(),
                                                                                dir,
                                                                                cx,
                                                                            );
                                                                        })
                                                                        .ok();
                                                                }),
                                                        );
                                                    }
                                                    if unmapped_neighbors > 1 {
                                                        let (this_weak, anchor) =
                                                            (this_weak.clone(), anchor.clone());
                                                        menu = menu.separator().item(
                                                            PopupMenuItem::new(batch_label.clone())
                                                                .on_click(move |_, _, cx| {
                                                                    this_weak
                                                                        .update(cx, |this, cx| {
                                                                            this.expand_neighbors(
                                                                                &anchor, cx,
                                                                            );
                                                                        })
                                                                        .ok();
                                                                }),
                                                        );
                                                    }
                                                    menu
                                                }),
                                            ),
                                    )
                                })
                                .child(
                                    div()
                                        .opacity(0.7)
                                        .group_hover(group_name, |s| s.opacity(1.0))
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "{id_base}-remove"
                                            )))
                                            .cursor_pointer()
                                            .ghost()
                                            .small()
                                            .icon(
                                                Icon::new(IconName::Close)
                                                    .small()
                                                    .text_color(header_fg),
                                            )
                                            .tooltip("Remove from map")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.remove_table(&remove_key, cx);
                                            })),
                                        ),
                                ),
                        ),
                )
                // Optional concise AI note explaining this table's role.
                .when_some(table.note.clone(), |el, note| {
                    el.child(
                        div()
                            .h(px(note_h))
                            .px(px(9.0 * self.zoom))
                            .flex()
                            .items_center()
                            .bg(theme.muted.opacity(0.6))
                            .border_b_1()
                            .border_color(row_border)
                            .text_size(tiny_font)
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(note),
                    )
                })
                // Fields list.
                .child(v_flex().children(col_rows))
                // Compact "+N hidden fields" toggle footer.
                .when(total_cols > MAX_COLLAPSED_COLUMNS, |el| {
                    let label = if expanded {
                        "Hide extra fields".to_owned()
                    } else {
                        format!(
                            "+{hidden_count} hidden {}",
                            plural(hidden_count, "field", "fields")
                        )
                    };
                    el.child(
                        div()
                            .id(SharedString::from(format!("{id_base}-toggle-cols")))
                            .h(px(footer_h))
                            .px(px(9.0 * self.zoom))
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .text_size(tiny_font)
                            .text_color(theme.muted_foreground)
                            .hover(|s| s.bg(theme.accent).text_color(theme.foreground))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if !this.expanded_cards.remove(&toggle_cols_key) {
                                    this.expanded_cards.insert(toggle_cols_key.clone());
                                }
                                this.rebuild_card_cache();
                                cx.notify();
                            }))
                            .child(label),
                    )
                })
                .into_any_element(),
        )
    }

    fn toggle_selected(&mut self, key: &TableRef, cx: &mut Context<Self>) {
        if self.selected.as_ref() == Some(key) {
            self.selected = None;
        } else {
            self.selected = Some(key.clone());
        }
        cx.notify();
    }

    fn render_edge_labels(&self, edges: &[EdgeGeometry], cx: &Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let dark = theme.is_dark();
        let mut labels = Vec::new();
        for edge in edges {
            let Some(rel) = self.map.relations.get(edge.index) else {
                continue;
            };
            let text = if let Some(label) = &rel.label {
                Some(label.clone())
            } else if edge.color_slot.is_some() && rel.source == RelationSource::Inferred {
                rel.cardinality.clone()
            } else {
                None
            };
            let Some(text) = text else {
                continue;
            };
            let (mx, my) = eval_cubic(edge.start, edge.ctrl1, edge.ctrl2, edge.end, 0.5);
            let (bg, fg, border) = if let Some(slot) = edge.color_slot {
                let jc = join_color(slot, dark);
                (jc.row_bg, jc.row_fg, jc.stroke)
            } else {
                (theme.background, theme.muted_foreground, theme.border)
            };
            labels.push(
                div()
                    .absolute()
                    .left(px(mx - 36.0))
                    .top(px(my - 10.0))
                    .px_1p5()
                    .py_0p5()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(bg)
                    .text_xs()
                    .text_color(fg)
                    .when(edge.dimmed, |el| el.opacity(0.25))
                    .child(text)
                    .into_any_element(),
            );
        }
        labels
    }

    fn render_header_overlay(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let tables_n = self.map.tables.len();
        let fk_n = self
            .map
            .relations
            .iter()
            .filter(|r| r.source == RelationSource::ForeignKey)
            .count();
        let inf_n = self
            .map
            .relations
            .iter()
            .filter(|r| r.source == RelationSource::Inferred)
            .count();

        let title = self
            .map
            .title
            .clone()
            .unwrap_or_else(|| "Database map".to_owned());

        let stats = match (fk_n, inf_n) {
            (0, 0) => format!("{tables_n} {}", plural(tables_n, "table", "tables")),
            (f, 0) => format!(
                "{tables_n} {} · {f} {}",
                plural(tables_n, "table", "tables"),
                plural(f, "join", "joins")
            ),
            (0, i) => format!(
                "{tables_n} {} · {i} inferred",
                plural(tables_n, "table", "tables")
            ),
            (f, i) => format!(
                "{tables_n} {} · {f} FK · {i} inferred",
                plural(tables_n, "table", "tables")
            ),
        };

        v_flex()
            .id("schema-map-header")
            .test_support()
            .absolute()
            .top_3()
            .left_3()
            .max_w(px(420.0))
            .px_3()
            .py_2()
            .gap_0p5()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background.opacity(0.95))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        Icon::default()
                            .data(MAP_ICON)
                            .xsmall()
                            .text_color(theme.primary),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(theme.foreground)
                            .child(title),
                    ),
            )
            .when_some(self.map.summary.clone(), |el, summary| {
                el.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(summary),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(stats)
                    .when(inf_n > 0, |el| {
                        el.child(
                            div()
                                .px_1()
                                .rounded_sm()
                                .bg(theme.warning.opacity(0.15))
                                .text_color(theme.warning)
                                .child("dashed = AI inferred"),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_inspector_overlay(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let target = self
            .hover
            .clone()
            .or_else(|| self.selected.clone().map(HoverTarget::Table))?;
        let (headline, badge, detail) = match target {
            HoverTarget::Edge(ix) => {
                let rel = self.map.relations.get(ix)?;
                let headline = format!(
                    "{}.{} → {}.{}",
                    rel.from_table, rel.from_column, rel.to_table, rel.to_column
                );
                let badge = match rel.source {
                    RelationSource::ForeignKey => rel
                        .name
                        .as_deref()
                        .map(|n| format!("FK · {n}"))
                        .unwrap_or_else(|| "Foreign key".to_owned()),
                    RelationSource::Inferred => match &rel.cardinality {
                        Some(card) => format!("AI inferred · {card}"),
                        None => "AI inferred".to_owned(),
                    },
                };
                let detail = rel.note.clone().or_else(|| rel.label.clone());
                (headline, badge, detail)
            }
            HoverTarget::Table(key) => {
                let table = self.map.tables.iter().find(|t| t.key() == key)?;
                let out_n = self
                    .map
                    .relations
                    .iter()
                    .filter(|r| r.from_ref() == key)
                    .count();
                let in_n = self
                    .map
                    .relations
                    .iter()
                    .filter(|r| r.to_ref() == key)
                    .count();
                let headline = key.display_name(true);
                let badge = format!("{out_n} outgoing · {in_n} incoming");
                (headline, badge, table.note.clone())
            }
            HoverTarget::Column { table, column } => {
                let headline = format!("{}.{}", table.table, column);
                let matching: Vec<String> = self
                    .map
                    .relations
                    .iter()
                    .filter_map(|r| {
                        if r.from_ref() == table && r.from_column.eq_ignore_ascii_case(&column) {
                            Some(format!("→ {}.{}", r.to_table, r.to_column))
                        } else if r.to_ref() == table && r.to_column.eq_ignore_ascii_case(&column) {
                            Some(format!("← {}.{}", r.from_table, r.from_column))
                        } else {
                            None
                        }
                    })
                    .collect();
                let badge = if matching.is_empty() {
                    "field".to_owned()
                } else {
                    matching.join("  ")
                };
                (headline, badge, None)
            }
        };

        Some(
            h_flex()
                .id("schema-map-inspector")
                .test_support()
                .absolute()
                .bottom_3()
                .left_3()
                .max_w(px(620.0))
                .px_3()
                .py_1p5()
                .gap_2()
                .items_center()
                .rounded_lg()
                .border_1()
                .border_color(theme.border)
                .bg(theme.background.opacity(0.95))
                .child(
                    div()
                        .flex_none()
                        .font_family(theme.mono_font_family.clone())
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.foreground)
                        .child(headline),
                )
                .child(
                    div()
                        .flex_none()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .bg(theme.muted)
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(badge),
                )
                .when_some(detail, |el, note| {
                    el.child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(note),
                    )
                })
                .into_any_element(),
        )
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let query = self.picker_filter.read(cx).value().trim().to_lowercase();

        let schemas: HashSet<&str> = self
            .known_tables
            .iter()
            .filter(|t| !t.schema.is_empty())
            .map(|t| t.schema.as_str())
            .collect();
        let show_schema = schemas.len() > 1;

        let mut matching: Vec<(&TableInfo, usize)> = self
            .known_tables
            .iter()
            .filter(|t| {
                query.is_empty()
                    || t.name.to_lowercase().contains(&query)
                    || t.schema.to_lowercase().contains(&query)
            })
            .map(|t| {
                let key = TableRef::new(t.schema.clone(), t.name.clone());
                let links = self
                    .catalog_index
                    .links_by_table
                    .get(&key)
                    .map(Vec::len)
                    .unwrap_or(0);
                (t, links)
            })
            .collect();
        // Put tables with relationships first so the best starting points surface immediately.
        matching.sort_by(|(a, a_links), (b, b_links)| {
            b_links
                .cmp(a_links)
                .then_with(|| a.schema.cmp(&b.schema))
                .then_with(|| a.name.cmp(&b.name))
        });
        let total_matches = matching.len();
        let rows: Vec<AnyElement> = matching
            .into_iter()
            .take(MAX_PICKER_ROWS)
            .map(|(t, links)| {
                let key = TableRef::new(t.schema.clone(), t.name.clone());
                let label = key.display_name(show_schema);
                let row_id = format!("picker-add-{}-{}", t.schema, t.name);
                let add_key = key.clone();
                h_flex()
                    .id(SharedString::from(row_id))
                    .test_support()
                    .px_2p5()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = Some(add_key.clone());
                        this.add_tables(vec![add_key.clone()], cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .text_color(theme.foreground)
                            .child(label),
                    )
                    .when(links > 0, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(theme.muted)
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!(
                                    "{links} {}",
                                    plural(links, "relation", "relations")
                                )),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .font_medium()
                            .text_color(theme.primary)
                            .child("+ Add"),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .id("schema-map-empty")
            .test_support()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p_6()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                v_flex()
                    .w(px(440.0))
                    .max_h(px(480.0))
                    .p_5()
                    .gap_3()
                    .rounded_xl()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background.opacity(0.97))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::default()
                                    .data(MAP_ICON)
                                    .small()
                                    .text_color(theme.primary),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_base()
                                    .font_semibold()
                                    .text_color(theme.foreground)
                                    .child("Database map"),
                            )
                            .child(
                                Button::new("map-ask-ai")
                                    .cursor_pointer()
                                    .primary()
                                    .xsmall()
                                    .icon(IconName::Bot)
                                    .label("Ask AI")
                                    .tooltip("Open AI chat to explore your schema")
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(SchemaMapEvent::AskAgent(None));
                                    })),
                            ),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        "Pick a table to start — then click +N on its card to pull in \
                                 related tables one by one, or ask AI to map a model for you.",
                    ))
                    .when(!self.known_tables.is_empty(), |el| {
                        el.child(
                            Input::new(&self.picker_filter)
                                .id("map-picker-filter")
                                .small()
                                .prefix(
                                    Icon::new(IconName::Search)
                                        .xsmall()
                                        .text_color(theme.muted_foreground),
                                ),
                        )
                        .child(
                            v_flex()
                                .id("map-picker-list")
                                .max_h(px(260.0))
                                .overflow_y_scroll()
                                .gap_0p5()
                                .when(rows.is_empty(), |list| {
                                    list.child(
                                        div()
                                            .px_2()
                                            .py_3()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child("No tables match."),
                                    )
                                })
                                .children(rows)
                                .when(total_matches > MAX_PICKER_ROWS, |list| {
                                    list.child(
                                        div()
                                            .px_2()
                                            .py_1()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(format!(
                                                "Showing {MAX_PICKER_ROWS} of {total_matches} \
                                                 tables — type to filter"
                                            )),
                                    )
                                }),
                        )
                    }),
            )
            .into_any_element()
    }
}

impl Render for SchemaMapPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_fit {
            self.fit_to_view();
        }
        let bounds = self.canvas_bounds.get();
        let viewport = (f32::from(bounds.size.width), f32::from(bounds.size.height));
        let show_schema = self.show_schema_prefix();
        let spotlight = self.compute_spotlight();
        let edges = self.compute_edges(&spotlight);
        let canvas_layer = self.render_canvas_layer(edges.clone(), cx);
        let edge_labels = self.render_edge_labels(&edges, cx);
        let cards: Vec<AnyElement> = self
            .map
            .tables
            .iter()
            .filter_map(|table| {
                self.render_table_card(table, show_schema, &spotlight, viewport, cx)
            })
            .collect();
        let is_empty = self.map.is_empty();
        let dragging = self.drag.is_some();

        div()
            .id("schema-map")
            .test_support()
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().background)
            .when(dragging, |el| el.cursor_grabbing())
            .when(!dragging && !is_empty, |el| el.cursor_grab())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    if this.map.is_empty() {
                        return;
                    }
                    this.drag = Some(DragMode::Pan {
                        start_mouse: event.position,
                        start_pan: this.pan,
                        moved: false,
                    });
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if let Some(drag) = this.drag.clone() {
                    // Safety net: if the mouse button was released over a popup menu or
                    // outside the window, drop the drag immediately so a card never sticks.
                    if event.pressed_button != Some(MouseButton::Left) {
                        let moved_card = matches!(drag, DragMode::Card { moved: true, .. });
                        this.drag = None;
                        if moved_card {
                            this.persist_app_change(cx);
                        }
                        cx.notify();
                        return;
                    }
                    match drag {
                        DragMode::Pan {
                            start_mouse,
                            start_pan,
                            moved,
                        } => {
                            let dx: f32 = (event.position.x - start_mouse.x).into();
                            let dy: f32 = (event.position.y - start_mouse.y).into();
                            let did_move = moved || dx.hypot(dy) > CLICK_THRESHOLD_PX;
                            this.pan = (start_pan.0 + dx, start_pan.1 + dy);
                            this.drag = Some(DragMode::Pan {
                                start_mouse,
                                start_pan,
                                moved: did_move,
                            });
                            cx.notify();
                        }
                        DragMode::Card {
                            key,
                            start_mouse,
                            start_pos,
                            moved,
                        } => {
                            let raw_dx: f32 = (event.position.x - start_mouse.x).into();
                            let raw_dy: f32 = (event.position.y - start_mouse.y).into();
                            let did_move = moved || raw_dx.hypot(raw_dy) > CLICK_THRESHOLD_PX;
                            if did_move
                                && let Some(table) =
                                    this.map.tables.iter_mut().find(|t| t.key() == key)
                            {
                                table.x = Some(start_pos.0 + raw_dx / this.zoom);
                                table.y = Some(start_pos.1 + raw_dy / this.zoom);
                            }
                            this.drag = Some(DragMode::Card {
                                key,
                                start_mouse,
                                start_pos,
                                moved: did_move,
                            });
                            cx.notify();
                        }
                    }
                    return;
                }

                // When hovering over empty space between cards, hit-test relationship curves.
                if matches!(
                    this.hover,
                    Some(HoverTarget::Table(_) | HoverTarget::Column { .. })
                ) {
                    return;
                }
                let bounds = this.canvas_bounds.get();
                let local_x: f32 = (event.position.x - bounds.origin.x).into();
                let local_y: f32 = (event.position.y - bounds.origin.y).into();
                let edges = this.last_edges.take();
                let hit = edges
                    .as_ref()
                    .and_then(|list| hit_test_edges(list, (local_x, local_y), EDGE_HIT_DISTANCE));
                this.last_edges.set(edges);
                let next = hit.map(HoverTarget::Edge);
                if this.hover != next {
                    this.hover = next;
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    let finished = this.drag.take();
                    match finished {
                        Some(DragMode::Card { moved: true, .. }) => {
                            this.persist_app_change(cx);
                        }
                        Some(DragMode::Card {
                            key, moved: false, ..
                        }) => {
                            this.toggle_selected(&key, cx);
                            return;
                        }
                        Some(DragMode::Pan { moved: false, .. }) => {
                            this.selected = None;
                        }
                        _ => {}
                    }
                    cx.notify();
                }),
            )
            // Native macOS trackpad multitouch pinch-to-zoom (captured before child cards so
            // pinching works smoothly anywhere over the canvas).
            .capture_pinch(cx.listener(|this, event: &PinchEvent, _, cx| {
                if this.map.is_empty() {
                    return;
                }
                let bounds = this.canvas_bounds.get();
                let anchor = (
                    f32::from(event.position.x - bounds.origin.x),
                    f32::from(event.position.y - bounds.origin.y),
                );
                let factor = (1.0 + event.delta).clamp(0.5, 2.0);
                if this.zoom_around(this.zoom * factor, anchor) {
                    cx.emit(SchemaMapEvent::ZoomChanged);
                }
                cx.stop_propagation();
                cx.notify();
            }))
            // Two-finger trackpad scroll pans smoothly; Cmd/Ctrl + scroll zooms around cursor.
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                if this.map.is_empty() {
                    return;
                }
                let delta = event.delta.pixel_delta(px(24.0));
                let dx: f32 = delta.x.into();
                let dy: f32 = delta.y.into();
                if event.modifiers.platform || event.modifiers.control {
                    let bounds = this.canvas_bounds.get();
                    let anchor = (
                        f32::from(event.position.x - bounds.origin.x),
                        f32::from(event.position.y - bounds.origin.y),
                    );
                    let factor = (1.0 + dy * 0.004).clamp(0.75, 1.35);
                    if this.zoom_around(this.zoom * factor, anchor) {
                        cx.emit(SchemaMapEvent::ZoomChanged);
                    }
                } else {
                    this.pan = (this.pan.0 + dx, this.pan.1 + dy);
                }
                cx.notify();
            }))
            .child(canvas_layer)
            .when(is_empty, |el| el.child(self.render_empty_state(cx)))
            .when(!is_empty, |el| {
                el.children(cards)
                    .children(edge_labels)
                    .child(self.render_header_overlay(cx))
                    .when_some(self.render_inspector_overlay(cx), |el, bar| el.child(bar))
            })
    }
}

fn quantize_half(v: f32) -> f32 {
    (v * 2.0).round() * 0.5
}

fn fk_to_relation(fk: &ForeignKey) -> MapRelation {
    MapRelation {
        from_schema: fk.from_schema.clone(),
        from_table: fk.from_table.clone(),
        from_column: fk.from_column.clone(),
        to_schema: fk.to_schema.clone(),
        to_table: fk.to_table.clone(),
        to_column: fk.to_column.clone(),
        source: RelationSource::ForeignKey,
        name: Some(fk.name.clone()),
        label: None,
        cardinality: Some("N:1".to_owned()),
        note: None,
    }
}

fn compact_type(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "character varying" => "varchar".to_owned(),
        "timestamp without time zone" => "timestamp".to_owned(),
        "timestamp with time zone" => "timestamptz".to_owned(),
        "double precision" => "float8".to_owned(),
        "boolean" => "bool".to_owned(),
        "integer" => "int".to_owned(),
        _ => raw.to_owned(),
    }
}

fn plural<'a>(count: usize, one: &'a str, many: &'a str) -> &'a str {
    if count == 1 { one } else { many }
}

const SOLID_ST: (Point<f32>, Point<f32>, Point<f32>) =
    (point(0.0, 1.0), point(0.0, 1.0), point(0.0, 1.0));

/// Appends an axis-aligned rectangle (2 triangles) directly to `path`.
fn push_rect(path: &mut Path<Pixels>, x: f32, y: f32, w: f32, h: f32) {
    let tl = point(px(x), px(y));
    let tr = point(px(x + w), px(y));
    let br = point(px(x + w), px(y + h));
    let bl = point(px(x), px(y + h));
    path.push_triangle((tl, tr, br), SOLID_ST);
    path.push_triangle((tl, br, bl), SOLID_ST);
}

/// Appends a stroked line segment quad (2 triangles) directly to `path`.
fn push_thick_segment(path: &mut Path<Pixels>, a: (f32, f32), b: (f32, f32), half_w: f32) {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let len = dx.hypot(dy);
    if len < 0.05 {
        return;
    }
    let nx = -dy / len * half_w;
    let ny = dx / len * half_w;
    let v0 = point(px(a.0 + nx), px(a.1 + ny));
    let v1 = point(px(b.0 + nx), px(b.1 + ny));
    let v2 = point(px(b.0 - nx), px(b.1 - ny));
    let v3 = point(px(a.0 - nx), px(a.1 - ny));
    path.push_triangle((v0, v1, v2), SOLID_ST);
    path.push_triangle((v0, v2, v3), SOLID_ST);
}

/// Emits a solid or dashed stroked cubic Bézier directly into `path` with 18 sampled
/// segments — orders of magnitude faster than CPU Lyon tessellation.
#[allow(clippy::too_many_arguments)]
fn push_cubic_stroke(
    path: &mut Path<Pixels>,
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    half_w: f32,
    dashed: bool,
    dash_len: f32,
    gap_len: f32,
) {
    const SAMPLES: usize = 18;
    let cycle = (dash_len + gap_len).max(1.0);
    let mut prev = p0;
    let mut dist = 0.0_f32;
    for step in 1..=SAMPLES {
        let t = step as f32 / SAMPLES as f32;
        let curr = eval_cubic(p0, p1, p2, p3, t);
        let seg_len = (curr.0 - prev.0).hypot(curr.1 - prev.1);
        if !dashed {
            push_thick_segment(path, prev, curr, half_w);
        } else if seg_len > 0.05 {
            // Walk dash/gap intervals along this linear sub-segment.
            let mut local = 0.0_f32;
            while local < seg_len {
                let phase = (dist + local) % cycle;
                let drawing = phase < dash_len;
                let rem_phase = if drawing {
                    dash_len - phase
                } else {
                    cycle - phase
                };
                let advance = rem_phase.min(seg_len - local);
                if drawing && advance > 0.05 {
                    let f0 = local / seg_len;
                    let f1 = (local + advance) / seg_len;
                    let a = (
                        prev.0 + (curr.0 - prev.0) * f0,
                        prev.1 + (curr.1 - prev.1) * f0,
                    );
                    let b = (
                        prev.0 + (curr.0 - prev.0) * f1,
                        prev.1 + (curr.1 - prev.1) * f1,
                    );
                    push_thick_segment(path, a, b, half_w);
                }
                local += advance;
            }
            dist += seg_len;
        }
        prev = curr;
    }
}

/// Appends a crisp filled triangular arrowhead pointing in unit direction `dir` at `tip`.
fn push_arrowhead(
    path: &mut Path<Pixels>,
    tip: (f32, f32),
    dir: (f32, f32),
    arrow_len: f32,
    arrow_half_w: f32,
) {
    let base_x = tip.0 - dir.0 * arrow_len;
    let base_y = tip.1 - dir.1 * arrow_len;
    let perp_x = -dir.1;
    let perp_y = dir.0;
    let p_tip = point(px(tip.0), px(tip.1));
    let p_left = point(
        px(base_x + perp_x * arrow_half_w),
        px(base_y + perp_y * arrow_half_w),
    );
    let p_right = point(
        px(base_x - perp_x * arrow_half_w),
        px(base_y - perp_y * arrow_half_w),
    );
    path.push_triangle((p_tip, p_left, p_right), SOLID_ST);
}

fn eval_cubic(
    p0: (f32, f32),
    p1: (f32, f32),
    p2: (f32, f32),
    p3: (f32, f32),
    t: f32,
) -> (f32, f32) {
    let u = 1.0 - t;
    let uu = u * u;
    let tt = t * t;
    let x = uu * u * p0.0 + 3.0 * uu * t * p1.0 + 3.0 * u * tt * p2.0 + tt * t * p3.0;
    let y = uu * u * p0.1 + 3.0 * uu * t * p1.1 + 3.0 * u * tt * p2.1 + tt * t * p3.1;
    (x, y)
}

/// Unit tangent vector pointing into the curve's end point `p3`.
fn end_tangent(p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), p3: (f32, f32)) -> (f32, f32) {
    let mut dx = p3.0 - p2.0;
    let mut dy = p3.1 - p2.1;
    if dx.hypot(dy) < 1e-3 {
        let prev = eval_cubic(p0, p1, p2, p3, 0.92);
        dx = p3.0 - prev.0;
        dy = p3.1 - prev.1;
    }
    let len = dx.hypot(dy).max(1e-4);
    (dx / len, dy / len)
}

fn dist_to_segment_sq(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let abx = b.0 - a.0;
    let aby = b.1 - a.1;
    let len_sq = abx * abx + aby * aby;
    if len_sq < 1e-6 {
        let dx = p.0 - a.0;
        let dy = p.1 - a.1;
        return dx * dx + dy * dy;
    }
    let t = (((p.0 - a.0) * abx + (p.1 - a.1) * aby) / len_sq).clamp(0.0, 1.0);
    let proj_x = a.0 + t * abx;
    let proj_y = a.1 + t * aby;
    let dx = p.0 - proj_x;
    let dy = p.1 - proj_y;
    dx * dx + dy * dy
}

fn hit_test_edges(edges: &[EdgeGeometry], pointer: (f32, f32), threshold: f32) -> Option<usize> {
    let max_sq = threshold * threshold;
    let mut best: Option<(usize, f32)> = None;
    const SAMPLES: usize = 16;

    for edge in edges {
        let mut prev = edge.start;
        for step in 1..=SAMPLES {
            let t = step as f32 / SAMPLES as f32;
            let curr = eval_cubic(edge.start, edge.ctrl1, edge.ctrl2, edge.end, t);
            let d_sq = dist_to_segment_sq(pointer, prev, curr);
            if d_sq <= max_sq && best.is_none_or(|(_, best_d)| d_sq < best_d) {
                best = Some((edge.index, d_sq));
            }
            prev = curr;
        }
    }
    best.map(|(ix, _)| ix)
}

#[cfg(test)]
mod tests {
    // No `use super::*`: `gpui_kit::*` would shadow the built-in `#[test]` macro.
    use super::{
        CatalogIndex, EdgeGeometry, MAX_EXPAND_NEIGHBORS_BATCH, RelationDir, compact_type,
        end_tangent, eval_cubic, hit_test_edges,
    };
    use tuplebase_core::db::{ForeignKey, SchemaRelations};
    use tuplebase_core::schema_map::{RelationSource, TableRef};

    #[test]
    fn compact_type_shortens_verbose_sql_types() {
        assert_eq!(compact_type("character varying"), "varchar");
        assert_eq!(compact_type("timestamp with time zone"), "timestamptz");
        assert_eq!(compact_type("integer"), "int");
        assert_eq!(compact_type("uuid"), "uuid");
    }

    #[test]
    fn end_tangent_points_along_final_curve_direction() {
        let (dx, dy) = end_tangent((0.0, 0.0), (50.0, 0.0), (50.0, 100.0), (100.0, 100.0));
        assert!((dx - 1.0).abs() < 1e-3);
        assert!(dy.abs() < 1e-3);
    }

    #[test]
    fn catalog_index_tracks_directional_links_and_bounds_batch_expand() {
        let mut fks = Vec::new();
        for i in 0..20 {
            fks.push(ForeignKey {
                name: format!("fk_{i}"),
                from_schema: "public".into(),
                from_table: format!("child_{i}"),
                from_column: "hub_id".into(),
                to_schema: "public".into(),
                to_table: "hub".into(),
                to_column: "id".into(),
            });
        }
        let index = CatalogIndex::build(&SchemaRelations {
            foreign_keys: fks,
            primary_keys: vec![],
        });
        let hub = TableRef::new("public", "hub");
        assert_eq!(index.links_by_table[&hub].len(), 20);
        assert!(
            index.links_by_table[&hub]
                .iter()
                .all(|l| l.dir == RelationDir::Incoming)
        );
        assert_eq!(
            index.links_by_table[&hub]
                .iter()
                .take(MAX_EXPAND_NEIGHBORS_BATCH)
                .count(),
            MAX_EXPAND_NEIGHBORS_BATCH
        );
        let child = TableRef::new("public", "child_0");
        assert_eq!(index.links_by_table[&child].len(), 1);
        assert_eq!(index.links_by_table[&child][0].dir, RelationDir::Outgoing);
    }

    #[test]
    fn hit_test_edges_detects_pointer_near_bezier_curve() {
        let edge = EdgeGeometry {
            index: 0,
            source: RelationSource::ForeignKey,
            start: (100.0, 100.0),
            ctrl1: (180.0, 100.0),
            ctrl2: (220.0, 200.0),
            end: (300.0, 200.0),
            color_slot: None,
            dimmed: false,
        };
        let mid = eval_cubic(edge.start, edge.ctrl1, edge.ctrl2, edge.end, 0.5);
        assert_eq!(
            hit_test_edges(std::slice::from_ref(&edge), mid, 10.0),
            Some(0)
        );
        assert_eq!(
            hit_test_edges(std::slice::from_ref(&edge), (mid.0, mid.1 + 5.0), 10.0),
            Some(0)
        );
        assert_eq!(hit_test_edges(&[edge], (mid.0, mid.1 + 40.0), 10.0), None);
    }
}
