//! Traverse a catalog and its member graphs without materializing a merged database.

use super::*;
use anyhow::Context;
use rusqlite::OpenFlags;
use std::collections::BTreeMap;
use std::path::{Component, Path};

row_id!(BundleDbId);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Endpoint {
    db: BundleDbId,
    function: i64,
}

struct Member {
    language: String,
    conn: Connection,
    projected: bool,
    unresolved: Option<FxHashMap<i64, Vec<UnresolvedCall>>>,
}

/// The call graph reachable from a source position in a bundle member.
pub struct BundleCallGraph {
    /// The selected function; `id` is the query-local graph node ID of the root.
    pub start: FunctionRef,
    pub graph: QueryGraph,
    /// Members whose source analysis stopped before convergence.
    pub partial_members: Vec<(String, SolverInfo)>,
}

/// Read ANI/NAPI bridge edges and the language-local call graph of each member.
/// A standalone analysis database returns `None`. Graph node IDs are local to
/// this query. Traversal uses the catalog database ID and the member's row ID.
pub fn bundle_call_graph(
    catalog: &Connection,
    catalog_path: &Path,
    file: &str,
    line: i64,
    dir: Direction,
    depth: u32,
    show_lambdas: bool,
) -> Result<Option<BundleCallGraph>> {
    if !table_exists(catalog, "databases")? {
        return Ok(None);
    }
    // Hold read snapshots for the catalog and each member throughout the
    // query. Replacing a bundle while it is inspected is unsupported; a
    // member that changed under the opened catalog fails the identity check.
    let catalog = catalog.unchecked_transaction()?;
    let schema: i64 =
        catalog.query_row("SELECT schema_version FROM analysis_run", [], |r| r.get(0))?;
    if schema != crate::META_SCHEMA_VERSION {
        bail!("unsupported bundle catalog schema v{schema}");
    }
    let path = catalog_path.canonicalize()?;
    let directory = path
        .parent()
        .context("bundle catalog has no parent directory")?;
    let mut members = BTreeMap::new();
    let mut partial_members = Vec::new();
    let mut start = None;
    let mut stmt = catalog.prepare(
        "SELECT db_id, language, relative_path, schema_version, content_digest FROM databases ORDER BY db_id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let db: BundleDbId = row.get(0)?;
        let language: String = row.get(1)?;
        let relative: String = row.get(2)?;
        let schema: i64 = row.get(3)?;
        let digest: Vec<u8> = row.get(4)?;
        let member = open_member(
            directory,
            &relative,
            &language,
            schema,
            &digest,
            show_lambdas,
        )?;
        if let Ok(outcome) = solver_outcome(&member.conn) {
            if outcome.partial {
                partial_members.push((language, outcome));
            }
        }
        if let Some(function) = find_functions_at(&member.conn, file, line)?
            .into_iter()
            .next()
        {
            if start.is_some() {
                bail!("multiple bundle members match {file}:{line}; use a longer --file path");
            }
            start = Some((
                Endpoint {
                    db,
                    function: function.id,
                },
                function,
            ));
        }
        members.insert(db, member);
    }
    let (endpoint, mut start) =
        start.with_context(|| format!("no function contains {file}:{line} in the bundle"))?;
    let mut reader = Traversal {
        catalog: &catalog,
        members,
        dir,
        functions: Vec::new(),
        ids: FxHashMap::default(),
        unresolved: Vec::new(),
        unresolved_ids: FxHashMap::default(),
    };
    let root = reader.function_id(endpoint);
    start.id = root;
    let graph = walk_call_graph(root, depth, |id| reader.read_node(id))?;
    Ok(Some(BundleCallGraph {
        start,
        graph,
        partial_members,
    }))
}

fn open_member(
    directory: &Path,
    relative: &str,
    language: &str,
    schema: i64,
    digest: &[u8],
    show_lambdas: bool,
) -> Result<Member> {
    let relative = Path::new(relative);
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!("invalid bundle member path: {}", relative.display());
    }
    let path = directory.join(relative);
    let path = path
        .canonicalize()
        .with_context(|| format!("locate bundle member {}", path.display()))?;
    if !path.starts_with(directory) {
        bail!(
            "bundle member is outside its catalog directory: {}",
            path.display()
        );
    }
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("open bundle member {}", path.display()))?;
    conn.execute_batch("BEGIN")?;
    let actual: i64 =
        conn.query_row("SELECT schema_version FROM analysis_run", [], |r| r.get(0))?;
    let supported = match language {
        "cxx" => crate::SUPPORTED_SCHEMA_VERSIONS.contains(&schema),
        "ecma" => schema == crate::ECMA_SCHEMA_VERSION,
        _ => false,
    };
    if !supported || actual != schema || crate::database_identity(&conn)?.as_bytes() != digest {
        bail!(
            "bundle member {} does not match its catalog identity or schema \
             (was the bundle replaced during inspection?)",
            path.display()
        );
    }
    if show_lambdas && language == "cxx" {
        crate::use_raw_relations(&conn)?;
    }
    let projected = crate::projection::public_projection_active(&conn)?;
    Ok(Member {
        language: language.to_owned(),
        conn,
        projected,
        unresolved: None,
    })
}

struct Traversal<'a> {
    catalog: &'a Connection,
    members: BTreeMap<BundleDbId, Member>,
    dir: Direction,
    functions: Vec<Endpoint>,
    ids: FxHashMap<Endpoint, i64>,
    unresolved: Vec<GraphNode>,
    unresolved_ids: FxHashMap<(BundleDbId, i64), i64>,
}

impl Traversal<'_> {
    fn function_id(&mut self, endpoint: Endpoint) -> i64 {
        *self.ids.entry(endpoint).or_insert_with(|| {
            let id = self.functions.len() as i64;
            self.functions.push(endpoint);
            id
        })
    }

    fn read_node(&mut self, id: i64) -> Result<(GraphNode, Vec<CallNeighbor>)> {
        if id < 0 {
            return Ok((self.unresolved[(-id - 1) as usize].clone(), Vec::new()));
        }
        let endpoint = self.functions[id as usize];
        let member = self.members.get_mut(&endpoint.db).with_context(|| {
            format!(
                "unknown endpoint database {} in bundle catalog",
                endpoint.db
            )
        })?;
        let (mut node, calls, unresolved) = member.read_function(endpoint.function, self.dir)?;
        let projected = member.projected;
        let language = member.language.clone();
        node.id = id;
        node.detail = format!("{language} {}", node.detail);
        let mut pending: Vec<(CallNeighbor, NeighborTarget)> = Vec::new();
        for (caller, callee, resolution, site) in calls {
            let function = match self.dir {
                Direction::Down => callee,
                Direction::Up => caller,
            };
            pending.push((
                (function, resolution, site),
                NeighborTarget::Function(function),
            ));
        }
        for (site_id, name, site) in unresolved {
            pending.push((
                (-site_id - 1, "unresolved", site),
                NeighborTarget::Unresolved { site_id, name },
            ));
        }
        if projected {
            pending.sort_by(|a, b| call_neighbor_order(&a.0, &b.0));
            pending.dedup_by(|a, b| same_call_neighbor(&a.0, &b.0));
        }
        let mut neighbors = Vec::new();
        for ((_, label, site), target) in pending {
            match target {
                NeighborTarget::Function(function) => {
                    neighbors.push((
                        self.function_id(Endpoint {
                            function,
                            ..endpoint
                        }),
                        label,
                        site,
                    ));
                }
                NeighborTarget::Unresolved { site_id, name } => {
                    let key = (endpoint.db, site_id);
                    let leaf = match self.unresolved_ids.get(&key) {
                        Some(&leaf) => leaf,
                        None => {
                            let leaf = -(self.unresolved.len() as i64) - 1;
                            self.unresolved.push(GraphNode {
                                id: leaf,
                                label: name,
                                detail: format!("{language} [unresolved]"),
                                kind: None,
                                loc_kind: None,
                            });
                            self.unresolved_ids.insert(key, leaf);
                            leaf
                        }
                    };
                    neighbors.push((leaf, label, site));
                }
            }
        }
        for (peer, kind, site) in self.bridge_neighbors(endpoint)? {
            neighbors.push((self.function_id(peer), kind, site));
        }
        Ok((node, neighbors))
    }

    fn bridge_neighbors(
        &self,
        endpoint: Endpoint,
    ) -> Result<Vec<(Endpoint, &'static str, EdgeSite)>> {
        let (here, there) = match self.dir {
            Direction::Down => ("caller", "callee"),
            Direction::Up => ("callee", "caller"),
        };
        let mut stmt = self.catalog.prepare_cached(&format!(
            "SELECT b.{there}_db_id, b.{there}_fn_id, b.kind, s.file_path, s.line, s.col
             FROM language_bridges b LEFT JOIN bridge_sites s ON s.bridge_id = b.id
             WHERE b.{here}_db_id = ?1 AND b.{here}_fn_id = ?2 ORDER BY b.id, s.id"
        ))?;
        let rows = stmt.query_map(rusqlite::params![endpoint.db, endpoint.function], |row| {
            let kind = match row.get_ref(2)?.as_str()? {
                "ani" => "ani",
                "napi" => "napi",
                _ => "language_bridge",
            };
            Ok((
                Endpoint {
                    db: row.get(0)?,
                    function: row.get(1)?,
                },
                kind,
                read_edge_site(row)?,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

type LocalEdge = (i64, i64, &'static str, EdgeSite);
type UnresolvedCall = (i64, String, EdgeSite);

enum NeighborTarget {
    Function(i64),
    Unresolved { site_id: i64, name: String },
}

impl Member {
    fn read_function(
        &mut self,
        id: i64,
        dir: Direction,
    ) -> Result<(GraphNode, Vec<LocalEdge>, Vec<UnresolvedCall>)> {
        let node = self
            .conn
            .prepare_cached(&format!("{FUNCTION_LABEL_SQL} WHERE f.id = ?1"))?
            .query_row([id], read_function_label)
            .with_context(|| format!("missing {} function {id} in bundle member", self.language))?;
        let column = match dir {
            Direction::Down => "caller_fn_id",
            Direction::Up => "callee_fn_id",
        };
        let calls = self
            .conn
            .prepare_cached(&format!(
                "{CALL_ADJACENCY_SQL} WHERE ce.{column} = ?1 ORDER BY ce.id"
            ))?
            .query_map([id], read_call_edge)?
            .collect::<rusqlite::Result<_>>()?;
        let unresolved = if dir == Direction::Down {
            self.take_unresolved(id)?
        } else {
            Vec::new()
        };
        Ok((node, calls, unresolved))
    }

    fn take_unresolved(&mut self, id: i64) -> Result<Vec<UnresolvedCall>> {
        // The exported unresolved relation is ordered by call site, so scan
        // it once per visited member instead of once per reached function.
        if self.unresolved.is_none() {
            let mut groups = FxHashMap::<_, Vec<_>>::default();
            let mut seen = FxHashSet::default();
            visit_unresolved_calls(&self.conn, self.projected, |site_id, caller, name, site| {
                if seen.insert((caller, name.clone(), site.path.clone(), site.line, site.col)) {
                    groups
                        .entry(caller)
                        .or_default()
                        .push((site_id, name, site));
                }
            })?;
            self.unresolved = Some(groups);
        }
        Ok(self
            .unresolved
            .as_mut()
            .unwrap()
            .remove(&id)
            .unwrap_or_default())
    }
}
