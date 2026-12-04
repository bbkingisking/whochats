#![cfg(feature = "simulator")]

use std::{fs, net::SocketAddr};
use whochats::backend::Engine;

fn address() -> SocketAddr {
    "127.0.0.1:19090".parse().unwrap()
}

#[test]
fn simulator_workspace_is_isolated_and_exclusively_owned() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("preview");
    let token = scratch.path().join("token");
    fs::write(&token, "a".repeat(64)).unwrap();
    let engine = Engine::open_simulator(&root, address(), &token).unwrap();
    assert!(root.join("hub/.agent-wechat-simulator").is_file());
    assert!(Engine::open_simulator(&root, address(), &token).is_err());
    drop(engine);
    assert!(Engine::open(&root.join("hub")).is_err());
    drop(Engine::open_simulator(&root, address(), &token).unwrap());
}

#[test]
fn simulator_refuses_existing_unmarked_data() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("real-data");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("important"), "keep").unwrap();
    let token = scratch.path().join("token");
    fs::write(&token, "a".repeat(64)).unwrap();
    assert!(Engine::open_simulator(&root, address(), &token).is_err());
    assert_eq!(fs::read_to_string(root.join("important")).unwrap(), "keep");
    assert!(!root.join(".agent-wechat-dev").exists());
}
