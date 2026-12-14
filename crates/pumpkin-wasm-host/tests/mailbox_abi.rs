//! Builds the same guest for `wasm32-wasip3` and Linux native WIT.
//! Run with `cargo test -p pumpkin-wasm-host --features v0_2 --test mailbox_abi`.
#![cfg(target_os = "linux")]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
};

use pumpkin_config::{AdvancedConfiguration, BasicConfiguration, TelemetryConfig};
use pumpkin_core::{data::VanillaData, server::Server};
use pumpkin_wasm_host::WasmPluginLoader;

struct MailboxAllocations;

static WATCHING: AtomicBool = AtomicBool::new(false);
static COPIES: AtomicUsize = AtomicUsize::new(0);

// SAFETY: all allocations and deallocations are forwarded to System with their original layout.
unsafe impl GlobalAlloc for MailboxAllocations {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // Track both lists in rejected calls, including the valid argument of a rejected pair.
        if WATCHING.load(Relaxed)
            && layout.align() == 1
            && matches!(layout.size(), 251 | 7_913 | 99_989 | 99_991)
        {
            COPIES.fetch_add(1, Relaxed);
        }
        // SAFETY: the caller supplied a valid allocation layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: this pointer and layout came from a System allocation.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: MailboxAllocations = MailboxAllocations;

const CHILD_FIXTURE: &str = "PUMPKIN_MAILBOX_ABI_TEST_FIXTURE";

fn build_fixture(target_dir: &Path, wasm: bool) -> PathBuf {
    let mut cargo = Command::new(env!("CARGO"));
    cargo
        .args([
            "build",
            "--locked",
            "-p",
            "pumpkin-plugin-api-v0_2",
            "--example",
            "mailbox_fixture",
            "--target-dir",
        ])
        .arg(target_dir);
    if wasm {
        cargo.args(["--target", "wasm32-wasip3"]);
    }
    assert!(
        cargo.status().is_ok_and(|status| status.success()),
        "failed to build the mailbox fixture"
    );
    target_dir.join(if wasm {
        "wasm32-wasip3/debug/examples/mailbox_fixture.wasm"
    } else {
        "debug/examples/libmailbox_fixture.so"
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn mailbox_abi_bounds_before_copying() -> Result<(), Box<dyn std::error::Error>> {
    if let Some(path) = std::env::var_os(CHILD_FIXTURE) {
        return exercise_mailbox(&PathBuf::from(path)).await;
    }

    let fixtures = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("mailbox-fixture");
    for wasm in [true, false] {
        let path = build_fixture(&fixtures, wasm);
        let root = tempfile::tempdir()?;
        // Plugin data uses cwd-relative paths; isolate it without changing the test runner's cwd.
        let status = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "mailbox_abi_bounds_before_copying",
                "--nocapture",
            ])
            .env(CHILD_FIXTURE, &path)
            .current_dir(root.path())
            .status()?;
        assert!(status.success(), "{}: {status}", path.display());
    }
    Ok(())
}

async fn exercise_mailbox(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let recipient = "é".repeat(128);
    let wasm = WasmPluginLoader::new(false);
    let native = wasm.native_wit_loader();
    let server = Server::new(
        BasicConfiguration {
            default_level_name: "world".into(),
            ..Default::default()
        },
        AdvancedConfiguration::default(),
        TelemetryConfig::default(),
        VanillaData::default(),
        vec![Arc::new(wasm), Arc::new(native)],
    )
    .await?;
    let manager = &server.plugin_manager;
    let id = manager.try_load_plugin(&server, path).await?;

    WATCHING.store(true, Relaxed);
    let reply = manager.send_message("mailbox-test", &recipient, &[]).await;
    WATCHING.store(false, Relaxed);
    let copies = COPIES.load(Relaxed);

    manager.unload_loaded(&id).await?;
    server.shutdown().await;
    assert_eq!(reply, Ok(Ok(b"passed".to_vec())), "{}", path.display());
    assert_eq!(
        copies,
        0,
        "{} copied an input before rejection",
        path.display()
    );
    Ok(())
}
