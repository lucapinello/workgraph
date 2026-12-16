pub mod feedback;
pub mod house;
pub mod service;
pub mod telegram;

/// The graph file inside a WG directory.
pub fn graph_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("graph.jsonl")
}
