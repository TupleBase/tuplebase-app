//! Visual schema map state, automatic layout and cross-process sync.
//!
//! Both the desktop app and `tuplebase-mcp` read and write `schema-maps.json` in the
//! config directory, just like `app_status` does for open connections. When an AI agent
//! calls `show_schema_map`, it bumps the connection's revision and writes the file
//! atomically; the running app notices the newer revision and renders the updated map.
//! Manual edits in the app write back too, so `get_schema_map` always sees what is on
//! screen and maps persist across restarts.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::time::SystemTime;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{config_dir, write_atomic};

pub const FILE: &str = "schema-maps.json";

/// Horizontal spacing between columns in the automatic layout, in world pixels.
const H_GAP: f32 = 104.0;
/// Vertical spacing between stacked cards in the same column.
const V_GAP: f32 = 34.0;
/// Vertical spacing between disconnected components.
const COMPONENT_GAP: f32 = 64.0;
/// How many unlinked single-table cards sit per row in the isolated grid.
const ISOLATED_PER_ROW: usize = 3;

/// Identifies a table (or collection) by its schema and name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TableRef {
    pub schema: String,
    pub table: String,
}

impl TableRef {
    pub fn new(schema: impl Into<String>, table: impl Into<String>) -> Self {
        Self {
            schema: schema.into(),
            table: table.into(),
        }
    }

    pub fn display_name(&self, show_schema: bool) -> String {
        if show_schema && !self.schema.is_empty() {
            format!("{}.{}", self.schema, self.table)
        } else {
            self.table.clone()
        }
    }
}

/// One table placed on the schema map.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MapTable {
    pub schema: String,
    pub table: String,
    /// Optional short explanation of this table's role (typically written by an AI agent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Columns emphasized on the card (such as key join or domain columns).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub highlight_columns: Vec<String>,
    /// Placed world-space X coordinate, or `None` when waiting for automatic layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f32>,
    /// Placed world-space Y coordinate, or `None` when waiting for automatic layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f32>,
}

impl MapTable {
    pub fn new(schema: impl Into<String>, table: impl Into<String>) -> Self {
        Self {
            schema: schema.into(),
            table: table.into(),
            note: None,
            highlight_columns: Vec::new(),
            x: None,
            y: None,
        }
    }

    pub fn key(&self) -> TableRef {
        TableRef {
            schema: self.schema.clone(),
            table: self.table.clone(),
        }
    }
}

/// Whether a relationship came from the database catalog or was inferred logically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationSource {
    /// Confirmed foreign key constraint in the database catalog (solid edge).
    ForeignKey,
    /// Logical or implicit relationship supplied by an AI agent (dashed edge).
    Inferred,
}

/// A directed relationship edge between two columns on the map.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MapRelation {
    pub from_schema: String,
    pub from_table: String,
    pub from_column: String,
    pub to_schema: String,
    pub to_table: String,
    pub to_column: String,
    pub source: RelationSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Cardinality such as `"N:1"`, `"1:1"`, `"1:N"`, `"N:M"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cardinality: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl MapRelation {
    pub fn from_ref(&self) -> TableRef {
        TableRef::new(self.from_schema.clone(), self.from_table.clone())
    }

    pub fn to_ref(&self) -> TableRef {
        TableRef::new(self.to_schema.clone(), self.to_table.clone())
    }

    /// Deduplication identity: two edges between the same column pair with the same
    /// source represent the same relationship.
    pub fn endpoint_key(&self) -> (&str, &str, &str, &str, &str, &str) {
        (
            &self.from_schema,
            &self.from_table,
            &self.from_column,
            &self.to_schema,
            &self.to_table,
            &self.to_column,
        )
    }
}

/// Who wrote the latest revision of a connection's schema map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdatedBy {
    #[default]
    App,
    Agent,
}

/// How an agent update combines with the tables already on the map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateMode {
    #[default]
    Replace,
    Add,
    Remove,
}

/// The schema map for one connection.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SchemaMap {
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub updated_by: UpdatedBy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<TableRef>,
    #[serde(default)]
    pub tables: Vec<MapTable>,
    #[serde(default)]
    pub relations: Vec<MapRelation>,
}

/// A batch of changes to apply to a [`SchemaMap`].
#[derive(Debug, Clone, Default)]
pub struct SchemaMapUpdate {
    pub mode: UpdateMode,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub focus: Option<TableRef>,
    pub tables: Vec<MapTable>,
    pub relations: Vec<MapRelation>,
    pub updated_by: UpdatedBy,
}

impl SchemaMap {
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    pub fn contains(&self, key: &TableRef) -> bool {
        self.tables
            .iter()
            .any(|t| t.schema == key.schema && t.table == key.table)
    }

    pub fn table_keys(&self) -> HashSet<TableRef> {
        self.tables.iter().map(MapTable::key).collect()
    }

    /// Applies an update in `Replace`, `Add` or `Remove` mode, keeping relations
    /// consistent with the remaining tables and avoiding duplicate entries.
    pub fn apply_update(&mut self, update: SchemaMapUpdate) {
        let SchemaMapUpdate {
            mode,
            title,
            summary,
            focus,
            tables,
            relations,
            updated_by,
        } = update;
        match mode {
            UpdateMode::Replace => {
                self.title = title;
                self.summary = summary;
                self.focus = focus;
                self.tables = dedup_tables(tables);
                self.relations = Vec::new();
                self.merge_relations(relations);
            }
            UpdateMode::Add => {
                if title.is_some() {
                    self.title = title;
                }
                if summary.is_some() {
                    self.summary = summary;
                }
                if focus.is_some() {
                    self.focus = focus;
                }
                for incoming in tables {
                    if let Some(existing) = self
                        .tables
                        .iter_mut()
                        .find(|t| t.schema == incoming.schema && t.table == incoming.table)
                    {
                        if incoming.note.is_some() {
                            existing.note = incoming.note;
                        }
                        if !incoming.highlight_columns.is_empty() {
                            existing.highlight_columns = incoming.highlight_columns;
                        }
                    } else {
                        self.tables.push(incoming);
                    }
                }
                self.merge_relations(relations);
            }
            UpdateMode::Remove => {
                let to_remove: HashSet<TableRef> = tables.into_iter().map(|t| t.key()).collect();
                self.tables.retain(|t| !to_remove.contains(&t.key()));
                if self.focus.as_ref().is_some_and(|f| to_remove.contains(f)) {
                    self.focus = None;
                }
                if title.is_some() {
                    self.title = title;
                }
                if summary.is_some() {
                    self.summary = summary;
                }
            }
        }
        let present = self.table_keys();
        self.relations
            .retain(|r| present.contains(&r.from_ref()) && present.contains(&r.to_ref()));
        self.revision = self.revision.saturating_add(1);
        self.updated_by = updated_by;
    }

    /// Merges `incoming` relations into `self.relations`, letting a catalog foreign key
    /// take precedence over an inferred edge between the same columns, while preserving
    /// any agent label or note.
    pub fn merge_relations(&mut self, incoming: Vec<MapRelation>) {
        for rel in incoming {
            if let Some(existing) = self
                .relations
                .iter_mut()
                .find(|e| e.endpoint_key() == rel.endpoint_key())
            {
                if rel.source == RelationSource::ForeignKey {
                    existing.source = RelationSource::ForeignKey;
                }
                if rel.name.is_some() {
                    existing.name = rel.name;
                }
                if rel.label.is_some() {
                    existing.label = rel.label;
                }
                if rel.cardinality.is_some() {
                    existing.cardinality = rel.cardinality;
                }
                if rel.note.is_some() {
                    existing.note = rel.note;
                }
            } else {
                self.relations.push(rel);
            }
        }
    }

    /// Clears saved positions so the next render runs a fresh automatic layout.
    pub fn clear_positions(&mut self) {
        for table in &mut self.tables {
            table.x = None;
            table.y = None;
        }
    }
}

fn dedup_tables(tables: Vec<MapTable>) -> Vec<MapTable> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(tables.len());
    for table in tables {
        if seen.insert(table.key()) {
            out.push(table);
        }
    }
    out
}

/// All connections' schema maps, stored in `schema-maps.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SchemaMapStore {
    #[serde(default)]
    pub maps: BTreeMap<String, SchemaMap>,
}

/// Serializes concurrent writes in the same process so two saves never race on the temp file.
static WRITING: Mutex<()> = Mutex::new(());

impl SchemaMapStore {
    pub fn load() -> Result<Self> {
        Self::load_from(&config_dir()?.join(FILE))
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(serde_json::from_str(&text).unwrap_or_default())
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&config_dir()?.join(FILE))
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        let _guard = WRITING
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        write_atomic(path, &serde_json::to_string_pretty(self)?)
    }

    /// Returns the file's modification time without reading its contents, or `None`
    /// when no map has been saved yet. Used by the app's background poller.
    pub fn modified() -> Option<SystemTime> {
        let path = config_dir().ok()?.join(FILE);
        fs::metadata(path).ok()?.modified().ok()
    }

    /// Reads, mutates one connection's map, and writes back atomically.
    pub fn update_connection<R>(
        connection: &str,
        mutate: impl FnOnce(&mut SchemaMap) -> R,
    ) -> Result<(SchemaMap, R)> {
        let path = config_dir()?.join(FILE);
        Self::update_connection_in(&path, connection, mutate)
    }

    pub fn update_connection_in<R>(
        path: &Path,
        connection: &str,
        mutate: impl FnOnce(&mut SchemaMap) -> R,
    ) -> Result<(SchemaMap, R)> {
        let _guard = WRITING
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut store = Self::load_from(path)?;
        let entry = store.maps.entry(connection.to_owned()).or_default();
        let out = mutate(entry);
        let updated = entry.clone();
        if updated.is_empty() && updated.title.is_none() && updated.summary.is_none() {
            // Keep the bumped revision so another process sees the clear, rather than
            // erasing the entry completely.
        }
        write_atomic(path, &serde_json::to_string_pretty(&store)?)?;
        Ok((updated, out))
    }

    pub fn rename_connection(old: &str, new: &str) -> Result<()> {
        let path = config_dir()?.join(FILE);
        Self::rename_connection_in(&path, old, new)
    }

    pub fn rename_connection_in(path: &Path, old: &str, new: &str) -> Result<()> {
        let _guard = WRITING
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut store = Self::load_from(path)?;
        if let Some(map) = store.maps.remove(old) {
            store.maps.insert(new.to_owned(), map);
            write_atomic(path, &serde_json::to_string_pretty(&store)?)?;
        }
        Ok(())
    }

    pub fn remove_connection(name: &str) -> Result<()> {
        let path = config_dir()?.join(FILE);
        Self::remove_connection_in(&path, name)
    }

    pub fn remove_connection_in(path: &Path, name: &str) -> Result<()> {
        let _guard = WRITING
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut store = Self::load_from(path)?;
        if store.maps.remove(name).is_some() {
            write_atomic(path, &serde_json::to_string_pretty(&store)?)?;
        }
        Ok(())
    }
}

/// Input geometry for one table card passed to [`layout_tables`].
#[derive(Debug, Clone)]
pub struct LayoutNode {
    pub key: TableRef,
    pub width: f32,
    pub height: f32,
    pub is_focus: bool,
}

/// Directed edge (`from` references `to`) used by [`layout_tables`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LayoutEdge {
    pub from: TableRef,
    pub to: TableRef,
}

/// Computes clean, non-overlapping world-space `(x, y)` coordinates for `nodes`.
///
/// Connected components are layered left-to-right (referenced parent tables on the left,
/// referencing child tables on the right). When a component contains a `focus` table, it
/// sits in the center column with its referenced parents to the left and referencing
/// children to the right. Barycenter sweeps reduce edge crossings, and isolated tables
/// pack into a compact grid below the connected components.
pub fn layout_tables(nodes: &[LayoutNode], edges: &[LayoutEdge]) -> HashMap<TableRef, (f32, f32)> {
    let mut positions = HashMap::with_capacity(nodes.len());
    if nodes.is_empty() {
        return positions;
    }

    let index_by_key: HashMap<&TableRef, usize> =
        nodes.iter().enumerate().map(|(i, n)| (&n.key, i)).collect();

    // Build deduplicated directed & undirected adjacency lists (ignoring self-loops for
    // layering so self-referencing tables don't skew ranks).
    let n = nodes.len();
    let mut outgoing: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut incoming: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut undirected: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut seen_edges: HashSet<(usize, usize)> = HashSet::new();

    for edge in edges {
        let (Some(&from), Some(&to)) = (index_by_key.get(&edge.from), index_by_key.get(&edge.to))
        else {
            continue;
        };
        if from == to || !seen_edges.insert((from, to)) {
            continue;
        }
        outgoing[from].push(to);
        incoming[to].push(from);
        if !undirected[from].contains(&to) {
            undirected[from].push(to);
            undirected[to].push(from);
        }
    }

    // Partition into connected components (preserving input order for determinism).
    let mut visited = vec![false; n];
    let mut connected_components: Vec<Vec<usize>> = Vec::new();
    let mut isolated: Vec<usize> = Vec::new();

    for start in 0..n {
        if visited[start] {
            continue;
        }
        let mut comp = Vec::new();
        let mut queue = VecDeque::new();
        visited[start] = true;
        queue.push_back(start);
        while let Some(u) = queue.pop_front() {
            comp.push(u);
            for &v in &undirected[u] {
                if !visited[v] {
                    visited[v] = true;
                    queue.push_back(v);
                }
            }
        }
        if comp.len() == 1 {
            isolated.push(comp[0]);
        } else {
            // Keep components sorted with the focused component first, then largest first.
            connected_components.push(comp);
        }
    }

    connected_components.sort_by(|a, b| {
        let a_focus = a.iter().any(|&i| nodes[i].is_focus);
        let b_focus = b.iter().any(|&i| nodes[i].is_focus);
        b_focus
            .cmp(&a_focus)
            .then_with(|| b.len().cmp(&a.len()))
            .then_with(|| a[0].cmp(&b[0]))
    });

    let mut cursor_y = 0.0_f32;

    for comp in &connected_components {
        let comp_positions = layout_component(comp, nodes, &outgoing, &incoming, &undirected);
        let mut max_bottom = cursor_y;
        for (idx, (x, y)) in comp_positions {
            let py = cursor_y + y;
            max_bottom = max_bottom.max(py + nodes[idx].height);
            positions.insert(nodes[idx].key.clone(), (x, py));
        }
        cursor_y = max_bottom + COMPONENT_GAP;
    }

    if !isolated.is_empty() {
        let col_widths = {
            let mut widths = [0.0_f32; ISOLATED_PER_ROW];
            for (pos, &idx) in isolated.iter().enumerate() {
                let col = pos % ISOLATED_PER_ROW;
                widths[col] = widths[col].max(nodes[idx].width);
            }
            widths
        };
        let mut row_y = cursor_y;
        for chunk in isolated.chunks(ISOLATED_PER_ROW) {
            let mut x = 0.0_f32;
            let mut row_h = 0.0_f32;
            for (col, &idx) in chunk.iter().enumerate() {
                positions.insert(nodes[idx].key.clone(), (x, row_y));
                x += col_widths[col] + H_GAP * 0.6;
                row_h = row_h.max(nodes[idx].height);
            }
            row_y += row_h + V_GAP;
        }
    }

    positions
}

/// Lays out one connected component with relative coordinates starting at `(0, 0)`.
fn layout_component(
    comp: &[usize],
    nodes: &[LayoutNode],
    outgoing: &[Vec<usize>],
    incoming: &[Vec<usize>],
    undirected: &[Vec<usize>],
) -> Vec<(usize, (f32, f32))> {
    let comp_set: HashSet<usize> = comp.iter().copied().collect();
    let focus = comp.iter().copied().find(|&i| nodes[i].is_focus);

    let layer_map: HashMap<usize, i32> = if let Some(focus) = focus {
        assign_focused_layers(focus, comp, outgoing, incoming, undirected)
    } else {
        assign_hierarchical_layers(comp, &comp_set, outgoing, incoming)
    };

    let min_layer = *layer_map.values().min().unwrap_or(&0);
    let max_layer = *layer_map.values().max().unwrap_or(&0);
    let num_layers = (max_layer - min_layer + 1) as usize;

    let mut columns: Vec<Vec<usize>> = vec![Vec::new(); num_layers];
    for &idx in comp {
        let col = (layer_map[&idx] - min_layer) as usize;
        columns[col].push(idx);
    }

    // Initial deterministic order inside each column: focus first, then higher degree, then name.
    for col in &mut columns {
        col.sort_by(|&a, &b| {
            nodes[b]
                .is_focus
                .cmp(&nodes[a].is_focus)
                .then_with(|| undirected[b].len().cmp(&undirected[a].len()))
                .then_with(|| nodes[a].key.cmp(&nodes[b].key))
        });
    }

    // Barycenter sweeps to minimize edge crossings between adjacent columns.
    for _ in 0..3 {
        // Left-to-right pass.
        for c in 1..num_layers {
            let (left, right) = columns.split_at_mut(c);
            order_by_neighbors(&mut right[0], &left[c - 1], undirected, nodes);
        }
        // Right-to-left pass.
        for c in (0..num_layers.saturating_sub(1)).rev() {
            let (left, right) = columns.split_at_mut(c + 1);
            order_by_neighbors(&mut left[c], &right[0], undirected, nodes);
        }
    }

    // Compute X offset for each column and total height of each column.
    let mut col_x = vec![0.0_f32; num_layers];
    let mut x = 0.0_f32;
    for (c, col) in columns.iter().enumerate() {
        col_x[c] = x;
        let width = col.iter().map(|&i| nodes[i].width).fold(0.0_f32, f32::max);
        x += width + H_GAP;
    }

    let col_heights: Vec<f32> = columns
        .iter()
        .map(|col| {
            if col.is_empty() {
                0.0
            } else {
                let sum: f32 = col.iter().map(|&i| nodes[i].height).sum();
                sum + V_GAP * (col.len().saturating_sub(1) as f32)
            }
        })
        .collect();
    let tallest = col_heights.iter().copied().fold(0.0_f32, f32::max);

    let mut out = Vec::with_capacity(comp.len());
    for (c, col) in columns.iter().enumerate() {
        let mut y = ((tallest - col_heights[c]) * 0.5).max(0.0);
        for &idx in col {
            out.push((idx, (col_x[c], y)));
            y += nodes[idx].height + V_GAP;
        }
    }
    out
}

/// Centers `focus` at layer 0: referenced parent tables go left (`-1, -2, ...`) and
/// referencing child tables go right (`+1, +2, ...`).
fn assign_focused_layers(
    focus: usize,
    comp: &[usize],
    outgoing: &[Vec<usize>],
    incoming: &[Vec<usize>],
    undirected: &[Vec<usize>],
) -> HashMap<usize, i32> {
    let mut layer: HashMap<usize, i32> = HashMap::with_capacity(comp.len());
    layer.insert(focus, 0);

    // Parents (tables that `focus` references via outgoing FKs) go to negative layers.
    let mut q = VecDeque::new();
    for &parent in &outgoing[focus] {
        if layer.insert(parent, -1).is_none() {
            q.push_back((parent, -1));
        }
    }
    while let Some((u, l)) = q.pop_front() {
        for &parent in &outgoing[u] {
            if let Entry::Vacant(e) = layer.entry(parent) {
                e.insert(l - 1);
                q.push_back((parent, l - 1));
            }
        }
    }

    // Children (tables that reference `focus` via incoming FKs) go to positive layers.
    for &child in &incoming[focus] {
        if layer.insert(child, 1).is_none() {
            q.push_back((child, 1));
        }
    }
    while let Some((u, l)) = q.pop_front() {
        for &child in &incoming[u] {
            if let Entry::Vacant(e) = layer.entry(child) {
                e.insert(l + 1);
                q.push_back((child, l + 1));
            }
        }
    }

    // Any remaining nodes reachable through mixed edge directions (e.g. a sibling lookup
    // table referenced by one of focus's children) get placed adjacent to their already-
    // layered neighbor in the natural direction of their edge.
    let mut frontier: VecDeque<usize> = layer.keys().copied().collect();
    while let Some(u) = frontier.pop_front() {
        let ul = layer[&u];
        for &v in &undirected[u] {
            if let Entry::Vacant(e) = layer.entry(v) {
                let vl = if outgoing[u].contains(&v) {
                    ul - 1
                } else {
                    ul + 1
                };
                e.insert(vl);
                frontier.push_back(v);
            }
        }
    }

    // Safety net for any node somehow still unranked.
    for &idx in comp {
        layer.entry(idx).or_insert(0);
    }
    layer
}

/// Hierarchical left-to-right layering: referenced parent tables (roots with no outgoing
/// FKs inside the component) sit on the left, and tables referencing them progress right.
/// Handles cycles gracefully via Kahn-style peel + fallback.
fn assign_hierarchical_layers(
    comp: &[usize],
    comp_set: &HashSet<usize>,
    outgoing: &[Vec<usize>],
    incoming: &[Vec<usize>],
) -> HashMap<usize, i32> {
    // Remaining unplaced parents for each node (edges `node -> parent` mean `parent`
    // should sit to the left of `node`).
    let mut rem_parents: HashMap<usize, usize> = comp
        .iter()
        .map(|&u| {
            let count = outgoing[u].iter().filter(|v| comp_set.contains(v)).count();
            (u, count)
        })
        .collect();

    let mut layer: HashMap<usize, i32> = HashMap::with_capacity(comp.len());
    let mut ready: VecDeque<usize> = comp
        .iter()
        .copied()
        .filter(|u| rem_parents[u] == 0)
        .collect();

    while layer.len() < comp.len() {
        if ready.is_empty() {
            // Break a cycle by picking the unplaced node with the fewest remaining
            // parents (preferring tables referenced by the most other tables).
            if let Some(&pick) = comp
                .iter()
                .filter(|u| !layer.contains_key(u))
                .min_by_key(|&&u| (rem_parents[&u], std::cmp::Reverse(incoming[u].len()), u))
            {
                ready.push_back(pick);
            } else {
                break;
            }
        }
        while let Some(u) = ready.pop_front() {
            if layer.contains_key(&u) {
                continue;
            }
            let l = outgoing[u]
                .iter()
                .filter_map(|p| layer.get(p).map(|pl| pl + 1))
                .max()
                .unwrap_or(0);
            layer.insert(u, l);
            for &child in &incoming[u] {
                if let Some(count) = rem_parents.get_mut(&child) {
                    *count = count.saturating_sub(1);
                    if *count == 0 && !layer.contains_key(&child) {
                        ready.push_back(child);
                    }
                }
            }
        }
    }

    layer
}

fn order_by_neighbors(
    col: &mut [usize],
    neighbor_col: &[usize],
    undirected: &[Vec<usize>],
    nodes: &[LayoutNode],
) {
    let neighbor_pos: HashMap<usize, f32> = neighbor_col
        .iter()
        .enumerate()
        .map(|(i, &u)| (u, i as f32))
        .collect();
    let current_pos: HashMap<usize, f32> = col
        .iter()
        .enumerate()
        .map(|(i, &u)| (u, i as f32))
        .collect();

    let barycenter = |u: usize| -> f32 {
        let mut sum = 0.0_f32;
        let mut count = 0usize;
        for &v in &undirected[u] {
            if let Some(&pos) = neighbor_pos.get(&v) {
                sum += pos;
                count += 1;
            }
        }
        if count == 0 {
            current_pos[&u]
        } else {
            sum / count as f32
        }
    };

    col.sort_by(|&a, &b| {
        barycenter(a)
            .total_cmp(&barycenter(b))
            .then_with(|| nodes[a].key.cmp(&nodes[b].key))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, height: f32, is_focus: bool) -> LayoutNode {
        LayoutNode {
            key: TableRef::new("public", name),
            width: 240.0,
            height,
            is_focus,
        }
    }

    fn edge(from: &str, to: &str) -> LayoutEdge {
        LayoutEdge {
            from: TableRef::new("public", from),
            to: TableRef::new("public", to),
        }
    }

    fn assert_no_overlap(nodes: &[LayoutNode], positions: &HashMap<TableRef, (f32, f32)>) {
        assert_eq!(nodes.len(), positions.len());
        for (i, a) in nodes.iter().enumerate() {
            let (ax, ay) = positions[&a.key];
            for b in &nodes[i + 1..] {
                let (bx, by) = positions[&b.key];
                let separated = ax + a.width <= bx
                    || bx + b.width <= ax
                    || ay + a.height <= by
                    || by + b.height <= ay;
                assert!(
                    separated,
                    "overlap between {:?} ({ax},{ay} {}x{}) and {:?} ({bx},{by} {}x{})",
                    a.key, a.width, a.height, b.key, b.width, b.height
                );
            }
        }
    }

    #[test]
    fn focused_layout_places_parents_left_and_children_right() {
        let nodes = vec![
            node("plans", 120.0, false),
            node("members", 180.0, true),
            node("orders", 160.0, false),
            node("addresses", 140.0, false),
        ];
        let edges = vec![
            edge("members", "plans"),
            edge("orders", "members"),
            edge("addresses", "members"),
        ];
        let pos = layout_tables(&nodes, &edges);
        assert_no_overlap(&nodes, &pos);
        let plans_x = pos[&TableRef::new("public", "plans")].0;
        let members_x = pos[&TableRef::new("public", "members")].0;
        let orders_x = pos[&TableRef::new("public", "orders")].0;
        let addresses_x = pos[&TableRef::new("public", "addresses")].0;
        assert!(plans_x < members_x, "parent should sit left of focus");
        assert!(members_x < orders_x, "child should sit right of focus");
        assert_eq!(orders_x, addresses_x);
    }

    #[test]
    fn layout_handles_cycles_self_loops_and_isolated_tables_without_overlap() {
        let nodes = vec![
            node("a", 150.0, false),
            node("b", 200.0, false),
            node("c", 130.0, false),
            node("lone_1", 110.0, false),
            node("lone_2", 140.0, false),
            node("lone_3", 120.0, false),
            node("lone_4", 160.0, false),
        ];
        let edges = vec![
            edge("a", "b"),
            edge("b", "c"),
            edge("c", "a"),
            edge("b", "b"),
        ];
        let pos = layout_tables(&nodes, &edges);
        assert_no_overlap(&nodes, &pos);
    }

    #[test]
    fn apply_update_supports_replace_add_and_remove_and_prunes_dangling_edges() {
        let mut map = SchemaMap::default();
        let rel = MapRelation {
            from_schema: "public".into(),
            from_table: "orders".into(),
            from_column: "member_id".into(),
            to_schema: "public".into(),
            to_table: "members".into(),
            to_column: "id".into(),
            source: RelationSource::Inferred,
            name: None,
            label: Some("placed by".into()),
            cardinality: Some("N:1".into()),
            note: Some("implicit join".into()),
        };
        map.apply_update(SchemaMapUpdate {
            mode: UpdateMode::Replace,
            title: Some("Member model".into()),
            summary: None,
            focus: Some(TableRef::new("public", "members")),
            tables: vec![
                MapTable::new("public", "members"),
                MapTable::new("public", "orders"),
            ],
            relations: vec![rel.clone()],
            updated_by: UpdatedBy::Agent,
        });
        assert_eq!(map.revision, 1);
        assert_eq!(map.tables.len(), 2);
        assert_eq!(map.relations.len(), 1);

        // Catalog FK upgrades an inferred edge while keeping the agent's note.
        let mut fk = rel;
        fk.source = RelationSource::ForeignKey;
        fk.name = Some("orders_member_id_fkey".into());
        fk.note = None;
        map.apply_update(SchemaMapUpdate {
            mode: UpdateMode::Add,
            tables: vec![MapTable::new("public", "invoices")],
            relations: vec![fk],
            updated_by: UpdatedBy::Agent,
            ..Default::default()
        });
        assert_eq!(map.revision, 2);
        assert_eq!(map.tables.len(), 3);
        assert_eq!(map.relations.len(), 1);
        assert_eq!(map.relations[0].source, RelationSource::ForeignKey);
        assert_eq!(map.relations[0].note.as_deref(), Some("implicit join"));

        // Removing `orders` prunes the relation that referenced it.
        map.apply_update(SchemaMapUpdate {
            mode: UpdateMode::Remove,
            tables: vec![MapTable::new("public", "orders")],
            updated_by: UpdatedBy::App,
            ..Default::default()
        });
        assert_eq!(map.revision, 3);
        assert_eq!(map.tables.len(), 2);
        assert!(map.relations.is_empty());
    }

    #[test]
    fn store_round_trips_renames_and_removes_connections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let (saved, _) = SchemaMapStore::update_connection_in(&path, "prod", |map| {
            map.apply_update(SchemaMapUpdate {
                mode: UpdateMode::Replace,
                title: Some("Billing".into()),
                tables: vec![MapTable::new("public", "invoices")],
                updated_by: UpdatedBy::Agent,
                ..Default::default()
            });
        })
        .unwrap();
        assert_eq!(saved.revision, 1);
        assert_eq!(saved.updated_by, UpdatedBy::Agent);

        SchemaMapStore::rename_connection_in(&path, "prod", "production").unwrap();
        let loaded = SchemaMapStore::load_from(&path).unwrap();
        assert!(!loaded.maps.contains_key("prod"));
        assert_eq!(loaded.maps["production"].title.as_deref(), Some("Billing"));

        SchemaMapStore::remove_connection_in(&path, "production").unwrap();
        let loaded = SchemaMapStore::load_from(&path).unwrap();
        assert!(loaded.maps.is_empty());
    }
}
