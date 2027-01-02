//! Settings discovery runs on a worker; rendering never probes CLIs or Git.
use monocode_core::{
    git,
    provider::{self, Kind},
};
use std::path::{Path, PathBuf};
#[derive(Clone, Debug)]
pub(super) struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub scope: String,
    pub provider: String,
}
#[derive(Clone, Debug)]
pub(super) struct McpServer {
    pub name: String,
    pub provider: String,
    pub scope: String,
    pub path: PathBuf,
    pub transport: String,
    pub status: String,
}
#[derive(Default)]
pub(super) struct Discovery {
    pub binaries: Vec<(Kind, Option<PathBuf>)>,
    pub skills: Vec<Skill>,
    pub mcp: Vec<McpServer>,
    pub mcp_error: Option<String>,
    pub worktrees: ResultTrees,
}
#[derive(Clone, Debug)]
pub(super) struct Tree {
    pub tree: git::Worktree,
    pub locked: bool,
    pub dirty: Option<bool>,
    pub unpushed: usize,
}
#[derive(Default)]
pub(super) struct ResultTrees {
    pub trees: Vec<Tree>,
    pub branches: Vec<git::Branch>,
    pub default_root: PathBuf,
    pub main: String,
    pub error: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum DiscoveryScope {
    Providers,
    Skills,
    Mcp,
    Worktrees,
}

pub(super) fn scope_for_section(section: super::Section) -> Option<DiscoveryScope> {
    match section {
        super::Section::Providers => Some(DiscoveryScope::Providers),
        super::Section::Skills => Some(DiscoveryScope::Skills),
        super::Section::Mcp => Some(DiscoveryScope::Mcp),
        super::Section::Worktrees => Some(DiscoveryScope::Worktrees),
        _ => None,
    }
}

pub(super) enum DiscoveryPayload {
    Providers(Vec<(Kind, Option<PathBuf>)>),
    Skills(Vec<Skill>),
    Mcp(Result<Vec<McpServer>, String>),
    Worktrees(ResultTrees),
}

pub(super) fn discover_scope(scope: DiscoveryScope, cwd: &str) -> DiscoveryPayload {
    match scope {
        DiscoveryScope::Providers => DiscoveryPayload::Providers(
            Kind::ALL
                .into_iter()
                .map(|k| (k, provider::resolve(k)))
                .collect(),
        ),
        DiscoveryScope::Skills => DiscoveryPayload::Skills(
            monocode_core::skills::list_skills(cwd.into(), None)
                .unwrap_or_default()
                .into_iter()
                .map(|s| {
                    let path = PathBuf::from(s.path);
                    Skill {
                        name: s.name,
                        description: s.description,
                        path,
                        scope: s.scope,
                        provider: s.source,
                    }
                })
                .collect(),
        ),
        DiscoveryScope::Mcp => {
            DiscoveryPayload::Mcp(monocode_core::mcp::mcp_discover(cwd.into()).map(|servers| {
                servers
                    .into_iter()
                    .map(|s| McpServer {
                        name: s.name,
                        provider: s.provider,
                        scope: s.scope,
                        path: s.config_path.into(),
                        transport: s.transport,
                        status: if s.enabled { "Configured" } else { "Disabled" }.into(),
                    })
                    .collect()
            }))
        }
        DiscoveryScope::Worktrees => DiscoveryPayload::Worktrees(discover_worktrees(cwd)),
    }
}

fn discover_worktrees(cwd: &str) -> ResultTrees {
    let mut worktrees = ResultTrees::default();
    if cwd.is_empty() {
        return worktrees;
    }
    match git::snapshot(Path::new(cwd)) {
        Ok(s) => {
            if let Some(main) = s.worktrees.first() {
                worktrees.main = main.path.clone();
                worktrees.default_root =
                    monocode_core::worktree_management::default_root(Path::new(&main.path));
            }
            worktrees.branches = s.branches;
            let secondary: Vec<_> = s.worktrees.into_iter().filter(|t| !t.main).collect();
            let statuses = monocode_core::worktree_management::statuses(Path::new(cwd), &secondary);
            worktrees.trees = secondary
                .into_iter()
                .zip(statuses)
                .map(|(tree, status)| Tree {
                    tree,
                    locked: status.0,
                    dirty: status.1,
                    unpushed: status.2,
                })
                .collect();
        }
        Err(e) => worktrees.error = Some(e),
    }
    worktrees
}
