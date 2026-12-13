//! Mermaid diagram subset parser + layout (flowchart, sequence, gitGraph, pie).
//!
//! Pure parse/layout only: no egui types, so the UI can draw the placed
//! geometry with its painter. `parse_mermaid` accepts the raw text of a
//! single ```mermaid block.
//!
//! # Supported subset and limitations
//!
//! Common
//! - `%%` comments are stripped to end-of-line before parsing. A `%%`
//!   inside a quoted label is also stripped (accepted approximation).
//! - Statements are split on newlines and `;`; blank lines are ignored.
//!   Splitting is quote-aware: a `;` inside single/double quotes does not
//!   split, and node-label bracket closers inside quotes do not close the
//!   label. A backslash escapes the next character only inside double
//!   quotes (mermaid labels normally use no escapes). A single quote
//!   opens a quoted span only at a label-start position (previous
//!   significant char `[({=` or start of statement), so an apostrophe
//!   inside a word (`A[don't]`) does not swallow the closer/edge.
//! - Input with more than 2000 lines yields `Unsupported { kind: "too-large" }`
//!   to bound work on pathological input. Empty input yields
//!   `Unsupported { kind: "empty" }`.
//! - The first meaningful token selects the diagram type: `flowchart` /
//!   `graph`, `sequenceDiagram`, `gitGraph`, `pie`. Anything else yields
//!   `Unsupported { kind: <first word> }`.
//!
//! Flowchart
//! - Header `flowchart LR|TD|RL|BT`; `graph` is accepted as a synonym.
//!   A missing or invalid direction defaults to `LR`.
//! - Node shapes: `id[label]` Rect, `id(label)` Rounded, `id([label])`
//!   Stadium, `id((label))` Circle, `id{label}` Diamond. A bare `id`
//!   creates a Rect node labelled with the id. Node ids are word-like
//!   tokens (alphanumerics and `_`); ids containing `-` are not supported
//!   because `-` also starts edge operators.
//! - Redeclaring a node with a bracketed label updates its label/shape
//!   (last wins); node order is first-appearance order. A later bare
//!   reference does not overwrite an existing label/shape.
//! - Edges: `-->` (arrow), `---` (plain), `-.->` (dashed arrow), `-.-`
//!   (dashed plain), `==>` (treated as a solid arrow), `===` (solid
//!   plain), `--x` / `--o` (treated as arrows). Labels are supported in
//!   the `-->|label|` / `--- |label|` form and in the `-- label -->`
//!   form. Chained edges `A --> B --> C` expand pairwise.
//! - `subgraph` … `end` structure is flattened: the group lines are
//!   ignored and nodes/edges inside are parsed as top-level. `direction`
//!   statements and `class`/`classDef`/`style`/`linkStyle`/`click` lines
//!   are ignored. `&` intersection node lists are not supported.
//!
//! Sequence
//! - `participant X` / `participant X as Label` (also `actor`).
//!   Participants used in messages before being declared are created
//!   implicitly in first-use order.
//! - Messages split on the first `:`; the text may contain colons.
//!   Arrows: `->>` solid+head, `-->>` dashed+head, `->` solid,
//!   `--` dashed, `-.` forms are not used in sequence diagrams;
//!   `-)` solid+open-head and `--)` dashed+open-head, `-x` solid+cross
//!   and `--x` dashed+cross are collapsed to `arrow_head = true`.
//!   `-->` is also accepted as solid+head.
//! - `activate`/`deactivate` lines are parsed and ignored: lifelines
//!   are always full height in the unit-based layout (the UI maps
//!   indices to pixels). A leading `+`/`-` activation suffix on a
//!   message target (`A->>+B:`) is likewise stripped and ignored.
//! - `Note over X:`, `Note left of X:`, `Note right of X:` record a
//!   [`SeqNote`] at the current message count. Notes over two
//!   participants keep only the first target.
//! - Block lines (`loop`, `alt`, `else`, `opt`, `par`, `and`, `rect`,
//!   `box`, `end`, `autonumber`, `title`) are ignored; messages inside
//!   blocks are captured in order without block structure (limitation).
//!
//! GitGraph
//! - `commit` with optional `id:"x"` / `tag:"t"` quoted values,
//!   `branch NAME`, `checkout NAME`, `merge NAME` with optional
//!   `id:"x"`.
//! - A point's label is its `id:"…"` value, else its `tag:"…"` value,
//!   else `""` (the layout `seq` disambiguates points); a commit carrying
//!   a `tag:` becomes a [`GitEventKind::Tag`] point. A merge whose source
//!   is the current lane records `from_lane = None`.
//! - Layout keeps lanes in creation order (`main` implicit lane 0),
//!   `seq` increments per commit/merge point across the whole diagram,
//!   branching copies the current lane tip, checkout of an unknown
//!   branch creates it, and a merge records `from_lane` and advances
//!   the merged lane's tip to the merge `seq`.
//!
//! Pie
//! - Optional `title <text>` line (a title on the `pie` header line is
//!   also accepted). Slices are `"label" : number`, `'label' : number`
//!   or bare `label : number`, split on the final colon.
//! - Values are stored raw as `f64`, including negative or zero values;
//!   clamping/rendering interpretation is left to the UI. Non-numeric
//!   slice lines are ignored.
//!
//! Layout
//! - Flowchart levels are longest-path levels computed by iterative
//!   relaxation capped at `node_count` iterations, so cyclic graphs
//!   still terminate with a placement for every node (levels in cycles
//!   are the capped relaxation result, not a longest simple path).
//! - Within a level, nodes keep first-appearance order. Edge points are
//!   a 3-point elbow polyline: exit point, one midpoint elbow, entry
//!   point. Self-loop edges are excluded from level relaxation entirely
//!   (they never bump their node's level) and form a small 4-point loop
//!   above the node; when any self-loop exists, a top margin equal to
//!   the loop height is reserved (all nodes shifted down, size grown)
//!   so every placed node/point stays inside the returned bbox.

use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Flowchart types

#[derive(Clone, Debug, PartialEq)]
pub enum MermaidShape {
    Rect,
    Rounded,
    Diamond,
    Stadium,
    Circle,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MermaidNode {
    pub id: String,
    pub label: String,
    pub shape: MermaidShape,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MermaidEdge {
    pub from: String,
    pub to: String,
    pub label: Option<String>,
    pub arrow: bool,
    pub dashed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowDir {
    LR,
    TD,
    RL,
    BT,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Flowchart {
    pub dir: FlowDir,
    pub nodes: Vec<MermaidNode>,
    pub edges: Vec<MermaidEdge>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlacedNode {
    pub id: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlacedEdge {
    pub from: String,
    pub to: String,
    pub label: Option<String>,
    pub arrow: bool,
    pub dashed: bool,
    pub points: Vec<(f32, f32)>,
}

// ---------------------------------------------------------------------------
// Sequence types

#[derive(Clone, Debug, PartialEq)]
pub struct Participant {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SeqMessage {
    pub from: usize,
    pub to: usize,
    pub text: String,
    pub dashed: bool,
    pub arrow_head: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SeqNote {
    pub target: usize,
    pub text: String,
    pub message_index: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SequenceDiagram {
    pub participants: Vec<Participant>,
    pub messages: Vec<SeqMessage>,
    pub notes: Vec<SeqNote>,
}

// ---------------------------------------------------------------------------
// GitGraph types

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitEventKind {
    Commit,
    Merge,
    Tag,
}

/// One parsed gitGraph statement that affects layout.
#[derive(Clone, Debug, PartialEq)]
pub enum GitEvent {
    Commit {
        id: Option<String>,
        tag: Option<String>,
    },
    Branch {
        name: String,
    },
    Checkout {
        name: String,
    },
    Merge {
        name: String,
        id: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct GitPoint {
    pub lane: usize,
    pub seq: usize,
    pub label: String,
    pub kind: GitEventKind,
    pub from_lane: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GitLayout {
    pub lanes: Vec<String>,
    pub points: Vec<GitPoint>,
    pub width_units: usize,
}

// ---------------------------------------------------------------------------
// Pie types

#[derive(Clone, Debug, PartialEq)]
pub struct PieSlice {
    pub label: String,
    pub value: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PieDiagram {
    pub title: Option<String>,
    pub slices: Vec<PieSlice>,
}

// ---------------------------------------------------------------------------
// Top-level diagram type

#[derive(Clone, Debug, PartialEq)]
pub enum Diagram {
    Flowchart(Flowchart),
    Sequence(SequenceDiagram),
    GitGraph(Vec<GitEvent>),
    Pie(PieDiagram),
    Unsupported { kind: String },
}

// ---------------------------------------------------------------------------
// Shared parsing helpers

const MAX_LINES: usize = 2000;

fn clean_label(s: &str) -> String {
    let t = s.trim();
    let bytes = t.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        // Doubled quote inside a quoted label is one literal quote
        // (`"a"";b"` → `a";b`, `'a''b'` → `a'b`).
        if first == b'"' && last == b'"' {
            return t[1..t.len() - 1].replace("\"\"", "\"").trim().to_string();
        }
        if first == b'\'' && last == b'\'' {
            return t[1..t.len() - 1].replace("''", "'").trim().to_string();
        }
    }
    t.to_string()
}

/// Whether a `'` at this position opens a quoted span: only at a
/// label-start position (previous significant character is one of
/// `[({=` or there is none — start of statement/line, skipping
/// spaces). An apostrophe inside a word (`don't`) must not enter
/// quote state, or the label closer and everything after it is lost.
fn single_quote_opens(prev_significant: Option<char>) -> bool {
    match prev_significant {
        None => true,
        Some(c) => matches!(c, '[' | '(' | '{' | '='),
    }
}

/// Strip `%%` comments per line, then split statements on newlines and
/// `;`. Quote-aware: `;` inside single/double quotes does not split; a
/// backslash escapes the next char only inside double quotes.
fn split_statements(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in src.lines() {
        let line = match line.find("%%") {
            Some(idx) => &line[..idx],
            None => line,
        };
        let mut cur = String::new();
        let mut quote: Option<char> = None;
        let mut escaped = false;
        // Last non-space character pushed into `cur` (reset at `;`).
        let mut prev_significant: Option<char> = None;
        for c in line.chars() {
            if escaped {
                cur.push(c);
                if !c.is_whitespace() {
                    prev_significant = Some(c);
                }
                escaped = false;
                continue;
            }
            if quote == Some('"') && c == '\\' {
                cur.push(c);
                escaped = true;
                continue;
            }
            match quote {
                Some(q) => {
                    cur.push(c);
                    if !c.is_whitespace() {
                        prev_significant = Some(c);
                    }
                    if c == q {
                        quote = None;
                    }
                }
                None => {
                    if c == '"' || (c == '\'' && single_quote_opens(prev_significant)) {
                        quote = Some(c);
                        cur.push(c);
                        prev_significant = Some(c);
                    } else if c == ';' {
                        let part = cur.trim();
                        if !part.is_empty() {
                            out.push(part.to_string());
                        }
                        cur.clear();
                        prev_significant = None;
                    } else {
                        cur.push(c);
                        if !c.is_whitespace() {
                            prev_significant = Some(c);
                        }
                    }
                }
            }
        }
        let part = cur.trim();
        if !part.is_empty() {
            out.push(part.to_string());
        }
    }
    out
}

/// Find `needle` in `haystack` ignoring matches inside single/double
/// quotes (backslash escapes only inside double quotes, as above).
fn find_unquoted(haystack: &str, needle: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    // Last non-space character seen; gates `'` entry exactly like
    // `split_statements` (label-start positions only).
    let mut prev_significant: Option<char> = None;
    let mut i = 0;
    while i < haystack.len() {
        let c = haystack[i..].chars().next()?;
        if escaped {
            escaped = false;
            if !c.is_whitespace() {
                prev_significant = Some(c);
            }
            i += c.len_utf8();
            continue;
        }
        if quote == Some('"') && c == '\\' {
            escaped = true;
            i += c.len_utf8();
            continue;
        }
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => {
                if c == '"' || (c == '\'' && single_quote_opens(prev_significant)) {
                    quote = Some(c);
                } else if haystack[i..].starts_with(needle) {
                    return Some(i);
                }
            }
        }
        if !c.is_whitespace() {
            prev_significant = Some(c);
        }
        i += c.len_utf8();
    }
    None
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())
        .filter(|p| p.eq_ignore_ascii_case(prefix))
        .map(|_| &s[prefix.len()..])
}

fn first_word(s: &str) -> &str {
    s.split_whitespace().next().unwrap_or("")
}

fn skip_ws(s: &str, pos: &mut usize) {
    let bytes = s.as_bytes();
    while *pos < bytes.len() && (bytes[*pos] == b' ' || bytes[*pos] == b'\t') {
        *pos += 1;
    }
}

pub fn parse_mermaid(src: &str) -> Diagram {
    if src.lines().count() > MAX_LINES {
        return Diagram::Unsupported {
            kind: "too-large".to_string(),
        };
    }
    let stmts = split_statements(src);
    let Some(first) = stmts.first() else {
        return Diagram::Unsupported {
            kind: "empty".to_string(),
        };
    };
    match first_word(first) {
        "flowchart" | "graph" => Diagram::Flowchart(parse_flowchart(&stmts)),
        "sequenceDiagram" => Diagram::Sequence(parse_sequence(&stmts)),
        "gitGraph" => Diagram::GitGraph(parse_gitgraph(&stmts)),
        "pie" => Diagram::Pie(parse_pie(&stmts)),
        other => Diagram::Unsupported {
            kind: other.to_string(),
        },
    }
}

// ---------------------------------------------------------------------------
// Flowchart parsing

fn register_node(
    nodes: &mut Vec<MermaidNode>,
    index: &mut HashMap<String, usize>,
    id: &str,
    label: Option<String>,
    shape: Option<MermaidShape>,
) -> String {
    match index.get(id) {
        Some(&i) => {
            if let (Some(label), Some(shape)) = (label, shape) {
                nodes[i].label = label;
                nodes[i].shape = shape;
            }
            id.to_string()
        }
        None => {
            index.insert(id.to_string(), nodes.len());
            let node = match (label, shape) {
                (Some(label), Some(shape)) => MermaidNode {
                    id: id.to_string(),
                    label,
                    shape,
                },
                _ => MermaidNode {
                    id: id.to_string(),
                    label: id.to_string(),
                    shape: MermaidShape::Rect,
                },
            };
            nodes.push(node);
            id.to_string()
        }
    }
}

/// Parse a node reference at `pos`. Returns the node id. A bracketed
/// form supplies label+shape; a bare id supplies neither.
fn parse_node_ref(
    s: &str,
    pos: &mut usize,
    nodes: &mut Vec<MermaidNode>,
    index: &mut HashMap<String, usize>,
) -> Option<String> {
    skip_ws(s, pos);
    let rest = &s[*pos..];
    let id_len = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .map(|c| c.len_utf8())
        .sum::<usize>();
    if id_len == 0 {
        return None;
    }
    let id = &rest[..id_len];
    *pos += id_len;
    let after = &s[*pos..];

    // (closer-prefix, closer-suffix, shape); order matters: longest first.
    let forms: [(&str, &str, MermaidShape); 7] = [
        ("([", "])", MermaidShape::Stadium),
        ("((", "))", MermaidShape::Circle),
        ("[[", "]]", MermaidShape::Rect),
        ("[(", ")]", MermaidShape::Rect),
        ("[", "]", MermaidShape::Rect),
        ("(", ")", MermaidShape::Rounded),
        ("{", "}", MermaidShape::Diamond),
    ];
    for (open, close, shape) in &forms {
        if let Some(inner) = after.strip_prefix(open) {
            let id_owned = id.to_string();
            return match find_unquoted(inner, close) {
                Some(end) => {
                    let label = clean_label(&inner[..end]);
                    *pos += open.len() + end + close.len();
                    Some(register_node(
                        nodes,
                        index,
                        &id_owned,
                        Some(label),
                        Some(shape.clone()),
                    ))
                }
                None => {
                    *pos = s.len();
                    Some(register_node(nodes, index, &id_owned, None, None))
                }
            };
        }
    }
    Some(register_node(nodes, index, id, None, None))
}

/// Parse an edge operator at `pos`; on success returns
/// (arrow, dashed, label) and advances past it (including a `|label|`).
fn parse_edge_op(s: &str, pos: &mut usize) -> Option<(bool, bool, Option<String>)> {
    skip_ws(s, pos);
    let rest = &s[*pos..];
    if rest.is_empty() {
        return None;
    }

    // Text-label forms first: `-- text -->`, `-. text .->`, `== text ==>`.
    // `-- text -->` / `-- text ---` (prefix "--" followed by whitespace)
    if (rest.starts_with("-- ") || rest.starts_with("--\t"))
        && !rest.starts_with("-->")
        && !rest.starts_with("---")
    {
        let body = &rest[2..];
        for (closer, arrow) in [("-->", true), ("---", false)] {
            if let Some(idx) = body.find(closer) {
                let label = clean_label(&body[..idx]);
                *pos += 2 + idx + closer.len();
                return Some((arrow, false, Some(label)));
            }
        }
        return None;
    }
    // `-. text .->`
    if rest.starts_with("-. ") || rest.starts_with("-.\t") {
        let body = &rest[2..];
        if let Some(idx) = body.find(".->") {
            let label = clean_label(&body[..idx]);
            *pos += 2 + idx + 3;
            return Some((true, true, Some(label)));
        }
        return None;
    }
    // `== text ==>`
    if rest.starts_with("== ") || rest.starts_with("==\t") {
        let body = &rest[2..];
        if let Some(idx) = body.find("==>") {
            let label = clean_label(&body[..idx]);
            *pos += 2 + idx + 3;
            return Some((true, false, Some(label)));
        }
        return None;
    }

    let (arrow, dashed, len): (bool, bool, usize) = if rest.starts_with("-.->") {
        (true, true, 4)
    } else if rest.starts_with("-->") || rest.starts_with("==>") {
        (true, false, 3)
    } else if rest.starts_with("-.-") {
        (false, true, 3)
    } else if rest.starts_with("---") || rest.starts_with("===") {
        (false, false, 3)
    } else if rest.starts_with("--x") || rest.starts_with("--o") {
        (true, false, 3)
    } else if rest.starts_with("--)") {
        (true, true, 3)
    } else if rest.starts_with("-)") {
        (true, false, 2)
    } else {
        return None;
    };
    *pos += len;

    // Optional `|label|` form.
    let mut label = None;
    let save = *pos;
    skip_ws(s, pos);
    if s[*pos..].starts_with('|') {
        let body = &s[*pos + 1..];
        if let Some(end) = body.find('|') {
            label = Some(clean_label(&body[..end]));
            *pos += 1 + end + 1;
        } else {
            *pos = save;
        }
    }
    Some((arrow, dashed, label))
}

fn parse_flowchart(stmts: &[String]) -> Flowchart {
    let mut dir = FlowDir::LR;
    let mut nodes: Vec<MermaidNode> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut edges: Vec<MermaidEdge> = Vec::new();

    for (i, stmt) in stmts.iter().enumerate() {
        let word = first_word(stmt);
        if i == 0 && (word == "flowchart" || word == "graph") {
            let mut it = stmt.split_whitespace();
            it.next();
            if let Some(d) = it.next() {
                dir = match d {
                    "TD" => FlowDir::TD,
                    "RL" => FlowDir::RL,
                    "BT" => FlowDir::BT,
                    _ => FlowDir::LR,
                };
            }
            continue;
        }
        match word {
            "subgraph" | "end" | "direction" | "classDef" | "class" | "style" | "linkStyle"
            | "click" => continue,
            _ => {}
        }

        let mut pos = 0usize;
        let Some(mut prev) = parse_node_ref(stmt, &mut pos, &mut nodes, &mut index) else {
            continue;
        };
        loop {
            skip_ws(stmt, &mut pos);
            if pos >= stmt.len() {
                break;
            }
            let Some((arrow, dashed, label)) = parse_edge_op(stmt, &mut pos) else {
                break;
            };
            let Some(curr) = parse_node_ref(stmt, &mut pos, &mut nodes, &mut index) else {
                break;
            };
            edges.push(MermaidEdge {
                from: prev.clone(),
                to: curr.clone(),
                label,
                arrow,
                dashed,
            });
            prev = curr;
        }
    }

    Flowchart { dir, nodes, edges }
}

// ---------------------------------------------------------------------------
// Flowchart layout

pub fn layout_flowchart(
    g: &Flowchart,
    node_w: f32,
    node_h: f32,
    gap_x: f32,
    gap_y: f32,
) -> (Vec<PlacedNode>, Vec<PlacedEdge>, (f32, f32)) {
    let n = g.nodes.len();
    if n == 0 {
        return (Vec::new(), Vec::new(), (0.0, 0.0));
    }
    let index: HashMap<&str, usize> = g
        .nodes
        .iter()
        .enumerate()
        .map(|(i, nd)| (nd.id.as_str(), i))
        .collect();

    // Longest-path levels by iterative relaxation, capped at n iterations
    // so cycles terminate (their levels grow until the cap). Self-loop
    // edges are excluded entirely: they must never bump their own level.
    let mut level = vec![0usize; n];
    for _ in 0..n {
        let mut changed = false;
        for e in &g.edges {
            if e.from == e.to {
                continue;
            }
            if let (Some(&f), Some(&t)) = (index.get(e.from.as_str()), index.get(e.to.as_str())) {
                if level[t] < level[f] + 1 {
                    level[t] = level[f] + 1;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Within-level index in first-appearance order.
    let mut within = vec![0usize; n];
    let mut counts: HashMap<usize, usize> = HashMap::new();
    for i in 0..n {
        let c = counts.entry(level[i]).or_insert(0);
        within[i] = *c;
        *c += 1;
    }

    let mut coords: Vec<(f32, f32)> = Vec::with_capacity(n);
    let mut max_x = 0.0f32;
    let mut max_y = 0.0f32;
    for i in 0..n {
        let l = level[i] as f32;
        let w = within[i] as f32;
        let (x, y) = match g.dir {
            FlowDir::LR | FlowDir::RL => (l * (node_w + gap_x), w * (node_h + gap_y)),
            FlowDir::TD | FlowDir::BT => (w * (node_w + gap_x), l * (node_h + gap_y)),
        };
        max_x = max_x.max(x);
        max_y = max_y.max(y);
        coords.push((x, y));
    }
    // Mirror for RL / BT.
    for (x, y) in coords.iter_mut() {
        match g.dir {
            FlowDir::RL => *x = max_x - *x,
            FlowDir::BT => *y = max_y - *y,
            _ => {}
        }
    }

    // Self-loops are drawn above their node (negative y offset); reserve
    // a top margin of the loop height whenever any self-loop exists so
    // all loop points stay inside the returned bbox.
    let loop_h = (node_h * 0.5).max(1.0);
    let top_margin = if g.edges.iter().any(|e| e.from == e.to) {
        loop_h
    } else {
        0.0
    };
    if top_margin > 0.0 {
        for (_, y) in coords.iter_mut() {
            *y += top_margin;
        }
    }

    let placed_nodes: Vec<PlacedNode> = g
        .nodes
        .iter()
        .enumerate()
        .map(|(i, nd)| PlacedNode {
            id: nd.id.clone(),
            x: coords[i].0,
            y: coords[i].1,
            w: node_w,
            h: node_h,
        })
        .collect();

    let size = if n == 0 {
        (0.0, 0.0)
    } else {
        (max_x + node_w, max_y + node_h + top_margin)
    };

    let by_id: HashMap<&str, (f32, f32)> = placed_nodes
        .iter()
        .map(|p| (p.id.as_str(), (p.x, p.y)))
        .collect();

    let placed_edges: Vec<PlacedEdge> = g
        .edges
        .iter()
        .map(|e| {
            let (fx, fy) = by_id.get(e.from.as_str()).copied().unwrap_or((0.0, 0.0));
            let (tx, ty) = by_id.get(e.to.as_str()).copied().unwrap_or((0.0, 0.0));
            let points = if e.from == e.to {
                vec![
                    (fx + node_w * 0.75, fy),
                    (fx + node_w * 0.75, fy - loop_h),
                    (fx + node_w * 0.25, fy - loop_h),
                    (fx + node_w * 0.25, fy),
                ]
            } else {
                let (exit, entry) = match g.dir {
                    FlowDir::LR => ((fx + node_w, fy + node_h / 2.0), (tx, ty + node_h / 2.0)),
                    FlowDir::RL => ((fx, fy + node_h / 2.0), (tx + node_w, ty + node_h / 2.0)),
                    FlowDir::TD => ((fx + node_w / 2.0, fy + node_h), (tx + node_w / 2.0, ty)),
                    FlowDir::BT => ((fx + node_w / 2.0, fy), (tx + node_w / 2.0, ty + node_h)),
                };
                let elbow = match g.dir {
                    FlowDir::LR | FlowDir::RL => ((exit.0 + entry.0) / 2.0, exit.1),
                    FlowDir::TD | FlowDir::BT => (exit.0, (exit.1 + entry.1) / 2.0),
                };
                vec![exit, elbow, entry]
            };
            PlacedEdge {
                from: e.from.clone(),
                to: e.to.clone(),
                label: e.label.clone(),
                arrow: e.arrow,
                dashed: e.dashed,
                points,
            }
        })
        .collect();

    (placed_nodes, placed_edges, size)
}

// ---------------------------------------------------------------------------
// Sequence parsing

fn ensure_participant(
    participants: &mut Vec<Participant>,
    index: &mut HashMap<String, usize>,
    id: &str,
    label: Option<&str>,
) -> usize {
    let id_clean = clean_label(id);
    if let Some(&i) = index.get(&id_clean) {
        if let Some(l) = label {
            participants[i].label = clean_label(l);
        }
        return i;
    }
    let i = participants.len();
    index.insert(id_clean.clone(), i);
    participants.push(Participant {
        label: label.map(clean_label).unwrap_or_else(|| id_clean.clone()),
        id: id_clean,
    });
    i
}

fn parse_sequence(stmts: &[String]) -> SequenceDiagram {
    let mut participants: Vec<Participant> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut messages: Vec<SeqMessage> = Vec::new();
    let mut notes: Vec<SeqNote> = Vec::new();

    // (operator, dashed, arrow_head); longest operators are listed and
    // ties at the same position resolve to the longest match.
    const OPS: [(&str, bool, bool); 10] = [
        ("-->>", true, true),
        ("->>", false, true),
        ("-->", false, true),
        ("--)", true, true),
        ("--x", true, true),
        ("->", false, false),
        ("--", true, false),
        ("-)", false, true),
        ("-x", false, true),
        ("-.", false, false),
    ];

    for (i, stmt) in stmts.iter().enumerate() {
        if i == 0 && first_word(stmt) == "sequenceDiagram" {
            continue;
        }
        let word = first_word(stmt);
        let lower = word.to_ascii_lowercase();
        match lower.as_str() {
            "participant" | "actor" => {
                let rest = stmt[word.len()..].trim();
                if rest.is_empty() {
                    continue;
                }
                match rest.find(" as ") {
                    Some(idx) => {
                        let id = rest[..idx].trim();
                        let label = rest[idx + 4..].trim();
                        ensure_participant(&mut participants, &mut index, id, Some(label));
                    }
                    None => {
                        ensure_participant(&mut participants, &mut index, rest, None);
                    }
                }
                continue;
            }
            "activate" | "deactivate" => continue,
            "note" => {
                let rest = stmt[word.len()..].trim();
                let target_part = if let Some(r) = strip_prefix_ci(rest, "over ") {
                    r
                } else if let Some(r) = strip_prefix_ci(rest, "left of ") {
                    r
                } else if let Some(r) = strip_prefix_ci(rest, "right of ") {
                    r
                } else {
                    rest
                };
                if let Some(colon) = target_part.find(':') {
                    let target_id = target_part[..colon].split(',').next().unwrap_or("").trim();
                    let text = target_part[colon + 1..].trim().to_string();
                    let target = ensure_participant(&mut participants, &mut index, target_id, None);
                    notes.push(SeqNote {
                        target,
                        text,
                        message_index: messages.len(),
                    });
                }
                continue;
            }
            "loop" | "alt" | "else" | "opt" | "par" | "and" | "rect" | "box" | "end"
            | "autonumber" | "title" | "critical" | "break" => continue,
            _ => {}
        }

        // Message: split on the first ':'; text may contain colons.
        let Some(colon) = stmt.find(':') else {
            continue;
        };
        let left = &stmt[..colon];
        let text = stmt[colon + 1..].trim().to_string();

        let mut best: Option<(usize, usize, bool, bool)> = None; // (idx, op_len, dashed, head)
        for (op, dashed, head) in OPS {
            if let Some(idx) = left.find(op) {
                let better = match best {
                    None => true,
                    Some((bidx, blen, _, _)) => idx < bidx || (idx == bidx && op.len() > blen),
                };
                if better {
                    best = Some((idx, op.len(), dashed, head));
                }
            }
        }
        let Some((idx, op_len, dashed, arrow_head)) = best else {
            continue;
        };
        let from_id = left[..idx].trim();
        // Strip a leading `+`/`-` activation suffix on the target
        // (`A->>+Bob:`); activation is ignored like activate lines.
        let to_raw = left[idx + op_len..].trim();
        let to_id = to_raw
            .strip_prefix('+')
            .or_else(|| to_raw.strip_prefix('-'))
            .unwrap_or(to_raw)
            .trim();
        if from_id.is_empty() || to_id.is_empty() {
            continue;
        }
        let from = ensure_participant(&mut participants, &mut index, from_id, None);
        let to = ensure_participant(&mut participants, &mut index, to_id, None);
        messages.push(SeqMessage {
            from,
            to,
            text,
            dashed,
            arrow_head,
        });
    }

    SequenceDiagram {
        participants,
        messages,
        notes,
    }
}

/// Height in abstract units: one header row plus one row per message
/// and per note. The UI maps units to pixels.
pub fn sequence_height_units(d: &SequenceDiagram) -> usize {
    1 + d.messages.len() + d.notes.len()
}

// ---------------------------------------------------------------------------
// GitGraph parsing + layout

fn quoted_after(stmt: &str, key: &str) -> Option<String> {
    // Find `key:` then a quoted value (single or double quotes).
    // Unquoted values are outside the supported subset.
    let rel = stmt.find(key)?;
    let rest = stmt[rel + key.len()..].trim_start();
    if let Some(unquoted) = rest.strip_prefix('"') {
        unquoted.find('"').map(|end| unquoted[..end].to_string())
    } else if let Some(unquoted) = rest.strip_prefix('\'') {
        unquoted.find('\'').map(|end| unquoted[..end].to_string())
    } else {
        None
    }
}

fn parse_gitgraph(stmts: &[String]) -> Vec<GitEvent> {
    let mut events = Vec::new();
    for (i, stmt) in stmts.iter().enumerate() {
        if i == 0 && first_word(stmt) == "gitGraph" {
            continue;
        }
        let mut it = stmt.split_whitespace();
        let Some(cmd) = it.next() else { continue };
        match cmd {
            "commit" => {
                let id = quoted_after(stmt, "id:");
                let tag = quoted_after(stmt, "tag:");
                events.push(GitEvent::Commit { id, tag });
            }
            "branch" => {
                if let Some(name) = it.next() {
                    events.push(GitEvent::Branch {
                        name: clean_label(name),
                    });
                }
            }
            "checkout" => {
                if let Some(name) = it.next() {
                    events.push(GitEvent::Checkout {
                        name: clean_label(name),
                    });
                }
            }
            "merge" => {
                if let Some(name) = it.next() {
                    let id = quoted_after(stmt, "id:");
                    events.push(GitEvent::Merge {
                        name: clean_label(name),
                        id,
                    });
                }
            }
            _ => {}
        }
    }
    events
}

pub fn layout_gitgraph(events: &[GitEvent]) -> GitLayout {
    let mut lanes: Vec<String> = vec!["main".to_string()];
    let mut lane_index: HashMap<String, usize> = HashMap::from([("main".to_string(), 0usize)]);
    // Tip seq per lane; None until the lane has a point.
    let mut tips: Vec<Option<usize>> = vec![None];
    let mut current: usize = 0;
    let mut seq: usize = 0;
    let mut points: Vec<GitPoint> = Vec::new();

    fn ensure_lane(
        lanes: &mut Vec<String>,
        lane_index: &mut HashMap<String, usize>,
        tips: &mut Vec<Option<usize>>,
        name: &str,
        tip: Option<usize>,
    ) -> usize {
        if let Some(&i) = lane_index.get(name) {
            return i;
        }
        let i = lanes.len();
        lanes.push(name.to_string());
        lane_index.insert(name.to_string(), i);
        tips.push(tip);
        i
    }

    for ev in events {
        match ev {
            GitEvent::Commit { id, tag } => {
                let kind = if tag.is_some() {
                    GitEventKind::Tag
                } else {
                    GitEventKind::Commit
                };
                points.push(GitPoint {
                    lane: current,
                    seq,
                    label: id.clone().or_else(|| tag.clone()).unwrap_or_default(),
                    kind,
                    from_lane: None,
                });
                tips[current] = Some(seq);
                seq += 1;
            }
            GitEvent::Branch { name } => {
                // `branch` creates the lane (copying the current tip)
                // without switching to it; only `checkout` switches.
                let tip = tips[current];
                ensure_lane(&mut lanes, &mut lane_index, &mut tips, name, tip);
            }
            GitEvent::Checkout { name } => {
                let tip = tips[current];
                current = ensure_lane(&mut lanes, &mut lane_index, &mut tips, name, tip);
            }
            GitEvent::Merge { name, id } => {
                let tip = tips[current];
                let source = ensure_lane(&mut lanes, &mut lane_index, &mut tips, name, tip);
                points.push(GitPoint {
                    lane: current,
                    seq,
                    label: id.clone().unwrap_or_default(),
                    kind: GitEventKind::Merge,
                    from_lane: if source == current {
                        None
                    } else {
                        Some(source)
                    },
                });
                tips[current] = Some(seq);
                tips[source] = Some(seq);
                seq += 1;
            }
        }
    }

    let width_units = lanes.len();
    GitLayout {
        lanes,
        points,
        width_units,
    }
}

// ---------------------------------------------------------------------------
// Pie parsing

fn parse_pie(stmts: &[String]) -> PieDiagram {
    let mut title: Option<String> = None;
    let mut slices: Vec<PieSlice> = Vec::new();

    for (i, stmt) in stmts.iter().enumerate() {
        let mut line: &str = stmt;
        if i == 0 {
            // Header: `pie`, optionally `pie title <text>` / `pie showData`.
            let rest = stmt.trim_start_matches("pie").trim();
            if let Some(t) = rest.strip_prefix("title ") {
                title = Some(clean_label(t.trim()));
            }
            continue;
        }
        if let Some(t) = line.strip_prefix("title ") {
            title = Some(clean_label(t.trim()));
            continue;
        }
        if let Some(t) = line.strip_prefix("title:") {
            title = Some(clean_label(t.trim()));
            continue;
        }
        // Slice: split on the final colon; non-numeric values ignored.
        line = line.trim();
        if let Some(colon) = line.rfind(':') {
            let label_part = &line[..colon];
            let value_part = line[colon + 1..].trim();
            if let Ok(value) = value_part.parse::<f64>() {
                slices.push(PieSlice {
                    label: clean_label(label_part),
                    value,
                });
            }
        }
    }

    PieDiagram { title, slices }
}

// ---------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use super::*;

    fn node<'a>(g: &'a Flowchart, id: &str) -> &'a MermaidNode {
        g.nodes.iter().find(|n| n.id == id).expect("node exists")
    }

    #[test]
    fn flowchart_parse_shapes_labels_and_chains() {
        let src = "\
flowchart LR
%% a comment line
A[Start] --> B{Ok?}
B -->|yes| C(Done)
C --> E([End])
D((Loop)) --> A
F --> B
G
A[Renamed]
G -- later --> H[Help]
";
        let Diagram::Flowchart(g) = parse_mermaid(src) else {
            panic!("expected flowchart");
        };
        assert_eq!(g.dir, FlowDir::LR);

        let order: Vec<&str> = g.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(order, ["A", "B", "C", "E", "D", "F", "G", "H"]);

        // Redeclaration updates label (last wins), shape re-declared Rect.
        assert_eq!(node(&g, "A").label, "Renamed");
        assert_eq!(node(&g, "A").shape, MermaidShape::Rect);
        assert_eq!(node(&g, "B").label, "Ok?");
        assert_eq!(node(&g, "B").shape, MermaidShape::Diamond);
        assert_eq!(node(&g, "C").label, "Done");
        assert_eq!(node(&g, "C").shape, MermaidShape::Rounded);
        assert_eq!(node(&g, "E").label, "End");
        assert_eq!(node(&g, "E").shape, MermaidShape::Stadium);
        assert_eq!(node(&g, "D").label, "Loop");
        assert_eq!(node(&g, "D").shape, MermaidShape::Circle);
        // Bare ids: label = id, Rect.
        assert_eq!(node(&g, "F").label, "F");
        assert_eq!(node(&g, "F").shape, MermaidShape::Rect);
        assert_eq!(node(&g, "G").label, "G");

        let triples: Vec<(&str, &str)> = g
            .edges
            .iter()
            .map(|e| (e.from.as_str(), e.to.as_str()))
            .collect();
        assert_eq!(
            triples,
            [
                ("A", "B"),
                ("B", "C"),
                ("C", "E"),
                ("D", "A"),
                ("F", "B"),
                ("G", "H")
            ]
        );
        assert_eq!(g.edges[0].label, None);
        assert!(g.edges[0].arrow && !g.edges[0].dashed);
        assert_eq!(g.edges[1].label.as_deref(), Some("yes"));
        // `-- later -->` text-label form.
        assert_eq!(g.edges[5].label.as_deref(), Some("later"));
        assert!(g.edges[5].arrow);
    }

    #[test]
    fn flowchart_default_dir_and_graph_synonym() {
        let Diagram::Flowchart(g) = parse_mermaid("flowchart XX\nA-->B\n") else {
            panic!("expected flowchart");
        };
        assert_eq!(g.dir, FlowDir::LR);
        let Diagram::Flowchart(g2) = parse_mermaid("graph TD\nA-->B\n") else {
            panic!("expected flowchart");
        };
        assert_eq!(g2.dir, FlowDir::TD);
    }

    #[test]
    fn flowchart_layout_lr_levels_positions_and_size() {
        let Diagram::Flowchart(g) = parse_mermaid("flowchart LR\nA-->B-->C\nA-->D\n") else {
            panic!("expected flowchart");
        };
        let (placed, edges, size) = layout_flowchart(&g, 100.0, 40.0, 20.0, 10.0);
        let at = |id: &str| placed.iter().find(|p| p.id == id).unwrap();
        // Levels: A=0, B=1, C=2, D=1 ; within-level order B before D.
        assert_eq!((at("A").x, at("A").y), (0.0, 0.0));
        assert_eq!((at("B").x, at("B").y), (120.0, 0.0));
        assert_eq!((at("C").x, at("C").y), (240.0, 0.0));
        assert_eq!((at("D").x, at("D").y), (120.0, 50.0));
        assert!(at("C").x > at("B").x && at("B").x > at("A").x);
        assert_eq!(size, (340.0, 90.0));
        assert_eq!(edges.len(), 3);
        // First edge A->B: exit right-center to entry left-center.
        assert_eq!(edges[0].points[0], (100.0, 20.0));
        assert_eq!(*edges[0].points.last().unwrap(), (120.0, 20.0));
    }

    #[test]
    fn flowchart_layout_td_transposes_and_rl_mirrors() {
        let Diagram::Flowchart(td) = parse_mermaid("flowchart TD\nA-->B-->C\nA-->D\n") else {
            panic!("expected flowchart");
        };
        let (placed, _, size) = layout_flowchart(&td, 100.0, 40.0, 20.0, 10.0);
        let at = |id: &str| placed.iter().find(|p| p.id == id).unwrap();
        assert_eq!((at("A").x, at("A").y), (0.0, 0.0));
        assert_eq!((at("B").x, at("B").y), (0.0, 50.0));
        assert_eq!((at("C").x, at("C").y), (0.0, 100.0));
        assert_eq!((at("D").x, at("D").y), (120.0, 50.0));
        assert_eq!(size, (220.0, 140.0));

        let Diagram::Flowchart(rl) = parse_mermaid("flowchart RL\nA-->B-->C\n") else {
            panic!("expected flowchart");
        };
        let (placed, _, size) = layout_flowchart(&rl, 100.0, 40.0, 20.0, 10.0);
        let at = |id: &str| placed.iter().find(|p| p.id == id).unwrap();
        assert_eq!(at("A").x, 240.0);
        assert_eq!(at("C").x, 0.0);
        assert_eq!(size.0, 340.0);
    }

    #[test]
    fn flowchart_layout_cycle_terminates_and_self_loop() {
        let Diagram::Flowchart(g) = parse_mermaid("flowchart LR\nA-->B\nB-->A\nC-->A\nA-->A\n")
        else {
            panic!("expected flowchart");
        };
        let (placed, edges, _) = layout_flowchart(&g, 80.0, 30.0, 10.0, 10.0);
        assert_eq!(placed.len(), g.nodes.len());
        assert!(placed.iter().all(|p| p.x.is_finite() && p.y.is_finite()));
        let self_loop = edges.iter().find(|e| e.from == "A" && e.to == "A").unwrap();
        assert!(self_loop.points.len() >= 3);
    }

    #[test]
    fn sequence_parse_participants_messages_and_notes() {
        let src = "\
sequenceDiagram
participant Alice as Alice L.
Alice->>Bob: hello: there
Bob-->>Alice: reply
Alice->Carol: plain
Carol--Bob: dashed plain
Note over Bob: remember this
participant Dave
Dave-)Alice: async note
Carol--xBob: cross
";
        let Diagram::Sequence(d) = parse_mermaid(src) else {
            panic!("expected sequence");
        };
        let ids: Vec<(&str, &str)> = d
            .participants
            .iter()
            .map(|p| (p.id.as_str(), p.label.as_str()))
            .collect();
        assert_eq!(
            ids,
            [
                ("Alice", "Alice L."),
                ("Bob", "Bob"),
                ("Carol", "Carol"),
                ("Dave", "Dave")
            ]
        );

        let msg = |i: usize| &d.messages[i];
        // ->> solid + head, text keeps colons after the first.
        assert_eq!(msg(0).text, "hello: there");
        assert!(!msg(0).dashed && msg(0).arrow_head);
        assert_eq!((msg(0).from, msg(0).to), (0, 1));
        // -->> dashed + head.
        assert!(msg(1).dashed && msg(1).arrow_head);
        // -> solid, no head.
        assert!(!msg(2).dashed && !msg(2).arrow_head);
        // -- dashed, no head.
        assert!(msg(3).dashed && !msg(3).arrow_head);
        // -) solid + head (open arrow collapsed to head).
        assert!(!msg(4).dashed && msg(4).arrow_head);
        assert_eq!((msg(4).from, msg(4).to), (3, 0));
        // --x dashed + head (cross collapsed to head).
        assert!(msg(5).dashed && msg(5).arrow_head);

        assert_eq!(d.notes.len(), 1);
        assert_eq!(d.notes[0].target, 1);
        assert_eq!(d.notes[0].text, "remember this");
        assert_eq!(d.notes[0].message_index, 4);

        assert_eq!(
            sequence_height_units(&d),
            1 + d.messages.len() + d.notes.len()
        );
    }

    #[test]
    fn gitgraph_parse_and_layout() {
        let src = "\
gitGraph
commit id:\"c1\"
commit
branch feature
checkout feature
commit id:\"f1\" tag:\"v1\"
checkout main
commit id:\"c2\"
merge feature id:\"m1\"
";
        let Diagram::GitGraph(events) = parse_mermaid(src) else {
            panic!("expected gitGraph");
        };
        let layout = layout_gitgraph(&events);
        assert_eq!(layout.lanes, ["main", "feature"]);
        assert_eq!(layout.width_units, 2);

        let labels: Vec<&str> = layout.points.iter().map(|p| p.label.as_str()).collect();
        assert_eq!(labels, ["c1", "", "f1", "c2", "m1"]);
        let seqs: Vec<usize> = layout.points.iter().map(|p| p.seq).collect();
        assert_eq!(seqs, [0, 1, 2, 3, 4]);
        assert_eq!(layout.points[0].kind, GitEventKind::Commit);
        assert_eq!(layout.points[2].kind, GitEventKind::Tag);
        assert_eq!(layout.points[2].lane, 1);
        let merge = layout.points.last().unwrap();
        assert_eq!(merge.kind, GitEventKind::Merge);
        assert_eq!(merge.lane, 0);
        assert_eq!(merge.from_lane, Some(1));
    }

    #[test]
    fn pie_parse_title_and_slices() {
        let src = "\
pie
title Pets
\"Cats\" : 30
'Dogs' : 20
Birds : 50
not a slice line
";
        let Diagram::Pie(d) = parse_mermaid(src) else {
            panic!("expected pie");
        };
        assert_eq!(d.title.as_deref(), Some("Pets"));
        assert_eq!(d.slices.len(), 3);
        assert_eq!(d.slices[0].label, "Cats");
        assert_eq!(d.slices[0].value, 30.0);
        assert_eq!(d.slices[1].label, "Dogs");
        assert_eq!(d.slices[1].value, 20.0);
        assert_eq!(d.slices[2].label, "Birds");
        assert_eq!(d.slices[2].value, 50.0);
    }

    #[test]
    fn flowchart_self_loop_does_not_corrupt_levels() {
        // Lone self-loop: the node stays at level 0.
        let Diagram::Flowchart(g) = parse_mermaid("flowchart LR\nA-->A\n") else {
            panic!("expected flowchart");
        };
        let (placed, _, _) = layout_flowchart(&g, 100.0, 40.0, 20.0, 10.0);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].x, 0.0);

        // Diamond + self-loop on the source: A<B,C<D level order preserved.
        let Diagram::Flowchart(g) =
            parse_mermaid("flowchart LR\nA-->B\nA-->C\nB-->D\nC-->D\nA-->A\n")
        else {
            panic!("expected flowchart");
        };
        let (placed, _, _) = layout_flowchart(&g, 100.0, 40.0, 20.0, 10.0);
        let at = |id: &str| placed.iter().find(|p| p.id == id).unwrap();
        assert_eq!(at("A").x, 0.0);
        assert_eq!(at("B").x, 120.0);
        assert_eq!(at("C").x, 120.0);
        assert_eq!(at("D").x, 240.0);
        assert!(at("A").x < at("D").x);
    }

    #[test]
    fn flowchart_self_loop_points_within_bbox() {
        for header in ["flowchart LR", "flowchart TD"] {
            for body in ["A-->A\n", "A-->B\nA-->C\nB-->D\nC-->D\nA-->A\n"] {
                let src = format!("{header}\n{body}");
                let Diagram::Flowchart(g) = parse_mermaid(&src) else {
                    panic!("expected flowchart");
                };
                let (placed, edges, (w, h)) = layout_flowchart(&g, 100.0, 40.0, 20.0, 10.0);
                for p in &placed {
                    assert!(
                        p.x >= 0.0 && p.y >= 0.0 && p.x + p.w <= w && p.y + p.h <= h,
                        "node {} outside bbox {w}x{h} in {src:?}",
                        p.id
                    );
                }
                for e in &edges {
                    for &(x, y) in &e.points {
                        assert!(
                            x >= 0.0 && y >= 0.0 && x <= w && y <= h,
                            "point ({x},{y}) outside bbox {w}x{h} in {src:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn flowchart_quoted_label_closers_and_semicolons() {
        let Diagram::Flowchart(g) = parse_mermaid("flowchart LR\nA[\"a]b\"] --> B\n") else {
            panic!("expected flowchart");
        };
        assert_eq!(node(&g, "A").label, "a]b");
        assert!(g.nodes.iter().any(|n| n.id == "B"));
        assert_eq!(g.edges.len(), 1);
        assert_eq!(
            (g.edges[0].from.as_str(), g.edges[0].to.as_str()),
            ("A", "B")
        );

        let Diagram::Flowchart(g) = parse_mermaid("flowchart LR\nA[\"a;b\"] --> B\n") else {
            panic!("expected flowchart");
        };
        assert_eq!(node(&g, "A").label, "a;b");
        let ids: Vec<&str> = g.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, ["A", "B"]);
        assert_eq!(g.edges.len(), 1);
        assert_eq!(
            (g.edges[0].from.as_str(), g.edges[0].to.as_str()),
            ("A", "B")
        );
    }

    #[test]
    fn sequence_note_prefix_case_and_activation_suffix() {
        let src = "\
sequenceDiagram
Alice->>+Bob: hi
Note Over Bob: hey
Note LEFT OF Alice: yo
";
        let Diagram::Sequence(d) = parse_mermaid(src) else {
            panic!("expected sequence");
        };
        let ids: Vec<&str> = d.participants.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["Alice", "Bob"]);
        assert_eq!(d.messages.len(), 1);
        assert_eq!((d.messages[0].from, d.messages[0].to), (0, 1));
        assert_eq!(d.notes.len(), 2);
        assert_eq!(d.notes[0].target, 1);
        assert_eq!(d.notes[1].target, 0);
    }

    #[test]
    fn gitgraph_tag_label_fallback_and_self_merge() {
        let Diagram::GitGraph(events) = parse_mermaid("gitGraph\ncommit tag:\"v1\"\nmerge main\n")
        else {
            panic!("expected gitGraph");
        };
        let layout = layout_gitgraph(&events);
        assert_eq!(layout.points[0].label, "v1");
        assert_eq!(layout.points[0].kind, GitEventKind::Tag);
        assert_eq!(layout.points[1].kind, GitEventKind::Merge);
        assert_eq!(layout.points[1].from_lane, None);
    }

    #[test]
    fn unsupported_empty_and_too_large() {
        assert_eq!(
            parse_mermaid("classDiagram\nclass Foo"),
            Diagram::Unsupported {
                kind: "classDiagram".to_string()
            }
        );
        assert_eq!(
            parse_mermaid("  \n%% only a comment\n\n"),
            Diagram::Unsupported {
                kind: "empty".to_string()
            }
        );
        let big = format!("flowchart LR\n{}", "A-->B\n".repeat(2000));
        assert_eq!(big.lines().count(), 2001);
        assert_eq!(
            parse_mermaid(&big),
            Diagram::Unsupported {
                kind: "too-large".to_string()
            }
        );
    }

    #[test]
    fn flowchart_apostrophe_in_label_does_not_swallow_closer_or_edge() {
        // `don't`: the `'` follows a word character, so it must not
        // open a quoted span (previously `]` + `--> B` were lost).
        let Diagram::Flowchart(g) = parse_mermaid("flowchart LR\nA[don't] --> B\n") else {
            panic!("expected flowchart");
        };
        assert_eq!(node(&g, "A").label, "don't");
        assert!(g.nodes.iter().any(|n| n.id == "B"));
        assert_eq!(g.edges.len(), 1);
        assert_eq!(
            (g.edges[0].from.as_str(), g.edges[0].to.as_str()),
            ("A", "B")
        );
    }

    #[test]
    fn doubled_quotes_in_quoted_labels_collapse_to_one() {
        // `""` inside a double-quoted label is one literal quote.
        let Diagram::Flowchart(g) = parse_mermaid("flowchart LR\nA[\"a\"\";b\"] --> B\n") else {
            panic!("expected flowchart");
        };
        assert_eq!(node(&g, "A").label, "a\";b");
        assert_eq!(g.edges.len(), 1);
        // Same rule for single-quoted labels (cleaning level).
        assert_eq!(clean_label("'a'';b'"), "a';b");
        assert_eq!(clean_label("\"a\"\"b\""), "a\"b");
    }

    #[test]
    fn flowchart_single_quoted_semicolon_label_still_quoted() {
        // `'` right after `[` still opens a span: the `;` inside is
        // not a statement split and the label+edge survive.
        let Diagram::Flowchart(g) = parse_mermaid("flowchart LR\nA['a;b'] --> B\n") else {
            panic!("expected flowchart");
        };
        assert_eq!(node(&g, "A").label, "a;b");
        assert_eq!(g.edges.len(), 1);
        assert_eq!(
            (g.edges[0].from.as_str(), g.edges[0].to.as_str()),
            ("A", "B")
        );
    }
}
