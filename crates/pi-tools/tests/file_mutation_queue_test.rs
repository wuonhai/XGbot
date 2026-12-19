use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pi_agent::AgentTool;
use pi_tools::edit::{EditOperations, EditTool, EditToolOptions};
use pi_tools::file_mutation_queue::{
    with_file_mutation_queue, with_file_mutation_queues, FileMutationQueue,
};
use pi_tools::write::{WriteOperations, WriteTool, WriteToolOptions};
use serde_json::json;
use tempfile::TempDir;

#[tokio::test]
async fn serializes_operations_for_same_file() {
    let queue = FileMutationQueue::new();
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("same.txt");
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));

    let o1 = Arc::clone(&order);
    let p1 = path.clone();
    let f1 = queue.with_queue(p1, || async move {
        o1.lock().unwrap().push("first:start");
        tokio::time::sleep(Duration::from_millis(40)).await;
        o1.lock().unwrap().push("first:end");
    });

    let o2 = Arc::clone(&order);
    let p2 = path.clone();
    let f2 = queue.with_queue(p2, || async move {
        o2.lock().unwrap().push("second:start");
        o2.lock().unwrap().push("second:end");
    });

    tokio::join!(f1, f2);
    assert_eq!(
        *order.lock().unwrap(),
        vec!["first:start", "first:end", "second:start", "second:end"]
    );
}

#[tokio::test]
async fn allows_different_files_to_proceed_in_parallel() {
    let queue = FileMutationQueue::new();
    let tmp = TempDir::new().unwrap();
    let a = tmp.path().join("a.txt");
    let b = tmp.path().join("b.txt");
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));

    let o1 = Arc::clone(&order);
    let f1 = queue.with_queue(a, || async move {
        o1.lock().unwrap().push("a:start");
        tokio::time::sleep(Duration::from_millis(50)).await;
        o1.lock().unwrap().push("a:end");
    });

    let o2 = Arc::clone(&order);
    let f2 = queue.with_queue(b, || async move {
        o2.lock().unwrap().push("b:start");
        tokio::time::sleep(Duration::from_millis(50)).await;
        o2.lock().unwrap().push("b:end");
    });

    tokio::join!(f1, f2);
    let events = order.lock().unwrap();
    let a_end = events.iter().position(|e| *e == "a:end").unwrap();
    let b_start = events.iter().position(|e| *e == "b:start").unwrap();
    assert!(b_start < a_end, "expected b to start before a ended: {events:?}");
}

#[tokio::test]
async fn shares_queue_for_missing_file_with_different_casing_on_windows() {
    if !cfg!(windows) {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let lower = tmp.path().join("new.txt");
    let upper = tmp.path().join("NEW.txt");
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));

    let o1 = Arc::clone(&order);
    let f1 = with_file_mutation_queue(lower, || async move {
        o1.lock().unwrap().push("lower:start");
        tokio::time::sleep(Duration::from_millis(40)).await;
        o1.lock().unwrap().push("lower:end");
    });

    let o2 = Arc::clone(&order);
    let f2 = with_file_mutation_queue(upper, || async move {
        o2.lock().unwrap().push("upper:start");
        o2.lock().unwrap().push("upper:end");
    });

    tokio::join!(f1, f2);
    assert_eq!(
        *order.lock().unwrap(),
        vec!["lower:start", "lower:end", "upper:start", "upper:end"]
    );
}

#[tokio::test]
async fn multi_path_queue_orders_overlapping_and_runs_disjoint_concurrently() {
    let tmp = TempDir::new().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    let c = tmp.path().join("c");
    let d = tmp.path().join("d");

    let order = Arc::new(Mutex::new(Vec::<usize>::new()));
    let notify = Arc::new(tokio::sync::Notify::new());
    let started = Arc::new(tokio::sync::Notify::new());

    let o1 = Arc::clone(&order);
    let n1 = Arc::clone(&notify);
    let s1 = Arc::clone(&started);
    let paths1 = vec![a.clone(), b.clone(), a.clone()];
    let h1 = tokio::spawn(async move {
        with_file_mutation_queues(&paths1, || async move {
            o1.lock().unwrap().push(1);
            s1.notify_one();
            n1.notified().await;
            Err::<(), &'static str>("first failed")
        })
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("first task should start inside queue");

    let o2 = Arc::clone(&order);
    let paths2 = vec![c.clone(), b.clone()];
    let h2 = tokio::spawn(async move {
        with_file_mutation_queues(&paths2, || async move {
            o2.lock().unwrap().push(2);
        })
        .await
    });

    // Yield to let h2 register before h3
    tokio::time::sleep(Duration::from_millis(15)).await;

    let o3 = Arc::clone(&order);
    let paths3 = vec![a.clone(), c.clone()];
    let h3 = tokio::spawn(async move {
        with_file_mutation_queues(&paths3, || async move {
            o3.lock().unwrap().push(3);
        })
        .await
    });

    // Disjoint path `d` should complete immediately while h1 is held!
    let o4 = Arc::clone(&order);
    with_file_mutation_queues(&[d], || async move {
        o4.lock().unwrap().push(4);
    })
    .await;

    assert_eq!(*order.lock().unwrap(), vec![1, 4]);

    notify.notify_one();
    assert_eq!(h1.await.unwrap(), Err("first failed"));
    h2.await.unwrap();
    h3.await.unwrap();
    assert_eq!(*order.lock().unwrap(), vec![1, 4, 2, 3]);
}

struct DelayedEditOps;

#[async_trait::async_trait]
impl EditOperations for DelayedEditOps {
    async fn access(&self, absolute_path: &Path) -> Result<(), std::io::Error> {
        tokio::fs::metadata(absolute_path).await.map(|_| ())
    }

    async fn read_file(&self, absolute_path: &Path) -> Result<Vec<u8>, std::io::Error> {
        let bytes = tokio::fs::read(absolute_path).await?;
        tokio::time::sleep(Duration::from_millis(30)).await;
        Ok(bytes)
    }

    async fn write_file(&self, absolute_path: &Path, content: &str) -> Result<(), std::io::Error> {
        tokio::time::sleep(Duration::from_millis(30)).await;
        tokio::fs::write(absolute_path, content).await
    }
}

struct DelayedWriteOps;

#[async_trait::async_trait]
impl WriteOperations for DelayedWriteOps {
    async fn mkdir(&self, _dir: &Path) -> Result<(), String> {
        Ok(())
    }

    async fn write_file(&self, absolute_path: &Path, content: &str) -> Result<(), String> {
        tokio::time::sleep(Duration::from_millis(10)).await;
        tokio::fs::write(absolute_path, content)
            .await
            .map_err(|e| e.to_string())
    }
}

#[tokio::test]
async fn preserves_both_parallel_edits_on_same_file() {
    let tmp = TempDir::new().unwrap();
    let file_path = tmp.path().join("parallel-edit.txt");
    tokio::fs::write(&file_path, "alpha\nbeta\ngamma\n")
        .await
        .unwrap();

    let edit = Arc::new(EditTool::with_options(
        tmp.path(),
        EditToolOptions {
            operations: Some(Arc::new(DelayedEditOps)),
        },
    ));

    let e1 = Arc::clone(&edit);
    let p1 = file_path.to_string_lossy().to_string();
    let h1 = tokio::spawn(async move {
        e1.execute(
            "call-1".into(),
            json!({ "path": p1, "edits": [{ "oldText": "alpha", "newText": "ALPHA" }] }),
            None,
            None,
        )
        .await
    });

    let e2 = Arc::clone(&edit);
    let p2 = file_path.to_string_lossy().to_string();
    let h2 = tokio::spawn(async move {
        e2.execute(
            "call-2".into(),
            json!({ "path": p2, "edits": [{ "oldText": "beta", "newText": "BETA" }] }),
            None,
            None,
        )
        .await
    });

    h1.await.unwrap().unwrap();
    h2.await.unwrap().unwrap();

    let content = tokio::fs::read_to_string(&file_path).await.unwrap();
    assert_eq!(content, "ALPHA\nBETA\ngamma\n");
}

#[tokio::test]
async fn shares_queue_between_edit_and_write() {
    let tmp = TempDir::new().unwrap();
    let file_path: PathBuf = tmp.path().join("mixed.txt");
    tokio::fs::write(&file_path, "original\n").await.unwrap();

    let edit = Arc::new(EditTool::with_options(
        tmp.path(),
        EditToolOptions {
            operations: Some(Arc::new(DelayedEditOps)),
        },
    ));
    let write = Arc::new(WriteTool::with_options(
        tmp.path(),
        WriteToolOptions {
            operations: Some(Arc::new(DelayedWriteOps)),
        },
    ));

    let p1 = file_path.to_string_lossy().to_string();
    let e_handle = tokio::spawn(async move {
        edit.execute(
            "call-1".into(),
            json!({ "path": p1, "edits": [{ "oldText": "original", "newText": "edited" }] }),
            None,
            None,
        )
        .await
    });

    tokio::time::sleep(Duration::from_millis(5)).await;

    let p2 = file_path.to_string_lossy().to_string();
    let w_handle = tokio::spawn(async move {
        write
            .execute(
                "call-2".into(),
                json!({ "path": p2, "content": "replacement\n" }),
                None,
                None,
            )
            .await
    });

    e_handle.await.unwrap().unwrap();
    w_handle.await.unwrap().unwrap();

    let content = tokio::fs::read_to_string(&file_path).await.unwrap();
    assert_eq!(content, "replacement\n");
}
