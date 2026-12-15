mod common;

use std::collections::BTreeSet;
use std::path::Path;

use common::*;
use davlog::repo::{MaintenanceLimits, Repo};
use git2::{Oid, Repository};

const LOW: MaintenanceLimits = MaintenanceLimits {
    loose_objects: 10,
    packs: 1,
};

fn commits(repo: &Repo, dir: &Path, n: usize) {
    for i in 0..n {
        let body = format!(
            "line one\nline two\nedit number {i}\n{}\n",
            "padding ".repeat(60)
        );
        write(dir, &format!("notes/n{}.md", i % 7), body.as_bytes());
        repo.commit_paths(
            &[format!("notes/n{}.md", i % 7)],
            &format!("edit {i}"),
            &sig(),
        )
        .unwrap();
    }
}

fn fresh(dir: &Path) -> Repository {
    Repository::open(dir).unwrap()
}

fn all_oids(dir: &Path) -> BTreeSet<Oid> {
    let repo = fresh(dir);
    let odb = repo.odb().unwrap();
    let mut ids = BTreeSet::new();
    odb.foreach(|id| {
        ids.insert(*id);
        true
    })
    .unwrap();
    ids
}

fn loose_count(dir: &Path) -> usize {
    let mut n = 0;
    for entry in std::fs::read_dir(dir.join(".git/objects"))
        .unwrap()
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.len() == 2 && name.chars().all(|c| c.is_ascii_hexdigit()) {
            // the directory may be removed by a repack while we count
            n += std::fs::read_dir(entry.path())
                .map(|d| d.count())
                .unwrap_or(0);
        }
    }
    n
}

fn packs(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir.join(".git/objects/pack"))
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    v.retain(|n| n.ends_with(".pack"));
    v.sort();
    v
}

fn objects_dir_bytes(dir: &Path) -> u64 {
    davlog::disk::dir_size(&dir.join(".git/objects"))
}

/// Every commit, tree and blob reachable from HEAD can be read.
fn assert_history_readable(dir: &Path, expected_commits: usize) {
    let repo = fresh(dir);
    let mut walk = repo.revwalk().unwrap();
    walk.push_head().unwrap();
    let mut n = 0;
    for id in walk {
        let commit = repo.find_commit(id.unwrap()).unwrap();
        commit
            .tree()
            .unwrap()
            .walk(git2::TreeWalkMode::PreOrder, |_, entry| {
                if entry.kind() == Some(git2::ObjectType::Blob) {
                    repo.find_blob(entry.id()).unwrap();
                }
                git2::TreeWalkResult::Ok
            })
            .unwrap();
        n += 1;
    }
    assert_eq!(n, expected_commits);
}

#[test]
fn packs_loose_objects_without_losing_anything() {
    let (dir, repo) = temp_repo("main");
    commits(&repo, dir.path(), 60);
    let before_ids = all_oids(dir.path());
    let before_loose = loose_count(dir.path());
    let before_bytes = objects_dir_bytes(dir.path());
    assert!(before_loose > 100, "{before_loose}");

    let report = repo.maintain(&LOW).unwrap();
    assert!(report.ran);
    assert_eq!(report.loose_before, before_loose);

    assert_eq!(all_oids(dir.path()), before_ids, "no object was lost");
    assert_eq!(loose_count(dir.path()), 0);
    assert_eq!(packs(dir.path()).len(), 1);
    // packing only the loose objects does not search for deltas, so it saves files, not bytes
    assert!(objects_dir_bytes(dir.path()) < before_bytes + before_bytes / 10);
    // rewriting everything into one pack does
    repo.maintain(&MaintenanceLimits {
        loose_objects: 0,
        packs: 0,
    })
    .unwrap();
    assert_eq!(packs(dir.path()).len(), 1);
    assert!(
        objects_dir_bytes(dir.path()) < before_bytes,
        "delta compression made it smaller"
    );
    assert_eq!(all_oids(dir.path()), before_ids, "no object was lost");
    assert_history_readable(dir.path(), 60);
    assert!(!repo.is_dirty().unwrap());
}

#[test]
fn does_nothing_below_the_limits() {
    let (dir, repo) = temp_repo("main");
    commits(&repo, dir.path(), 3);
    let before = loose_count(dir.path());
    let report = repo
        .maintain(&MaintenanceLimits {
            loose_objects: 10_000,
            packs: 20,
        })
        .unwrap();
    assert!(!report.ran);
    assert_eq!(loose_count(dir.path()), before);
    assert!(packs(dir.path()).is_empty());
}

#[test]
fn running_again_on_a_packed_repo_keeps_one_pack_and_every_object() {
    let (dir, repo) = temp_repo("main");
    commits(&repo, dir.path(), 30);
    repo.maintain(&LOW).unwrap();
    let packs_after_first = packs(dir.path());
    let ids = all_oids(dir.path());
    // forced: even with a single pack and nothing loose
    repo.maintain(&MaintenanceLimits {
        loose_objects: 0,
        packs: 0,
    })
    .unwrap();
    // The pack's name can differ between runs (delta search is multi-threaded), so check
    // what matters: still exactly one pack, holding the same objects.
    assert_eq!(packs_after_first.len(), 1);
    assert_eq!(packs(dir.path()).len(), 1);
    assert_eq!(all_oids(dir.path()), ids);
    assert_history_readable(dir.path(), 30);
}

#[test]
fn unreachable_objects_are_kept() {
    let (dir, repo) = temp_repo("main");
    commits(&repo, dir.path(), 20);
    let garbage = repo.with_repository(|r| r.blob(b"nobody points at me").unwrap());
    repo.maintain(&LOW).unwrap();
    let fresh_repo = fresh(dir.path());
    assert_eq!(
        fresh_repo.find_blob(garbage).unwrap().content(),
        b"nobody points at me"
    );
}

#[test]
fn several_packs_are_consolidated_into_one() {
    let (dir, repo) = temp_repo("main");
    for round in 0..3 {
        commits(&repo, dir.path(), 15);
        // each round packs only what is loose, leaving several packs when run with a pack limit above 3
        repo.maintain(&MaintenanceLimits {
            loose_objects: 5,
            packs: 100,
        })
        .unwrap();
        let _ = round;
    }
    // with the limit above the pack count nothing consolidates, so each run with loose
    // objects above the limit still makes a pack; consolidation happens when packs > limit
    let ids = all_oids(dir.path());
    repo.maintain(&MaintenanceLimits {
        loose_objects: 100_000,
        packs: 1,
    })
    .unwrap();
    assert_eq!(packs(dir.path()).len(), 1);
    assert_eq!(all_oids(dir.path()), ids);
    assert_history_readable(dir.path(), 45);
}

#[test]
fn a_pack_with_a_keep_file_is_left_alone() {
    let (dir, repo) = temp_repo("main");
    commits(&repo, dir.path(), 20);
    repo.maintain(&LOW).unwrap();
    let kept = packs(dir.path()).remove(0);
    std::fs::write(
        dir.path().join(format!(
            ".git/objects/pack/{}",
            kept.replace(".pack", ".keep")
        )),
        "",
    )
    .unwrap();
    commits(&repo, dir.path(), 20);
    repo.maintain(&MaintenanceLimits {
        loose_objects: 5,
        packs: 0,
    })
    .unwrap();
    assert!(packs(dir.path()).contains(&kept), "a kept pack survives");
    assert_history_readable(dir.path(), 40);
}

#[test]
fn commits_made_while_maintenance_runs_are_never_lost() {
    let (dir, repo) = temp_repo("main");
    commits(&repo, dir.path(), 20);
    let committing = repo.clone();
    let path = dir.path().to_path_buf();
    let writer = std::thread::spawn(move || {
        for i in 0..120 {
            let rel = format!("live/f{}.md", i % 11);
            write(
                &path,
                &rel,
                format!("live edit {i}\n{}", "x".repeat(200)).as_bytes(),
            );
            committing
                .commit_paths(&[rel], &format!("live {i}"), &sig())
                .unwrap();
        }
    });
    let mut runs = 0;
    while !writer.is_finished() {
        repo.maintain(&MaintenanceLimits {
            loose_objects: 5,
            packs: 2,
        })
        .unwrap();
        runs += 1;
    }
    writer.join().unwrap();
    assert!(runs >= 1);
    repo.maintain(&MaintenanceLimits {
        loose_objects: 0,
        packs: 0,
    })
    .unwrap();
    assert_history_readable(dir.path(), 140);
    assert!(!repo.is_dirty().unwrap());
}

#[test]
fn an_empty_repository_is_fine() {
    let (dir, repo) = temp_repo("main");
    let report = repo
        .maintain(&MaintenanceLimits {
            loose_objects: 0,
            packs: 0,
        })
        .unwrap();
    assert!(!report.ran || report.objects == 0);
    assert!(packs(dir.path()).is_empty());
}

/// A repack killed while it writes its pack leaves `pack_git2_*` behind. Only one that has
/// not been written to for a while is removed: a fresh one may belong to a repack that is
/// still working.
#[test]
fn a_partial_pack_left_by_a_killed_repack_is_removed_once_stale() {
    let (dir, repo) = temp_repo("main");
    commits(&repo, dir.path(), 15);
    let pack_dir = dir.path().join(".git/objects/pack");
    std::fs::create_dir_all(&pack_dir).unwrap();
    let age = |name: &str, hours: u64| {
        let path = pack_dir.join(name);
        std::fs::write(&path, "partial").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(
                std::time::SystemTime::now() - std::time::Duration::from_secs(hours * 3600),
            )
            .unwrap();
        path
    };
    let stale = age("pack_git2_0123456789abcdef", 2);
    let fresh_partial = age("pack_git2_fedcba9876543210", 0);
    // git's own temporary files are not ours to remove
    let foreign = age("tmp_pack_AbCdEf", 2);
    assert!(repo.maintain(&LOW).unwrap().ran);
    assert!(!stale.exists(), "the stale partial pack is removed");
    assert!(
        fresh_partial.exists(),
        "a recent one may still be written to"
    );
    assert!(
        foreign.exists(),
        "only libgit2's own partial packs are removed"
    );
}

#[test]
fn stale_verification_directories_are_cleaned_up() {
    let (dir, repo) = temp_repo("main");
    commits(&repo, dir.path(), 15);
    let stale = dir.path().join(".git/davlog-tmp/verify-stale/objects/pack");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("leftover"), "x").unwrap();
    repo.maintain(&LOW).unwrap();
    assert!(!dir.path().join(".git/davlog-tmp/verify-stale").exists());
}

#[test]
fn a_run_packs_only_the_loose_objects_and_leaves_existing_packs_alone() {
    let (dir, repo) = temp_repo("main");
    commits(&repo, dir.path(), 30);
    repo.maintain(&LOW).unwrap();
    let first = packs(dir.path());
    assert_eq!(first.len(), 1);
    commits(&repo, dir.path(), 30);
    let ids = all_oids(dir.path());
    // packs (1) is not above the limit (5), so this must not rewrite the first pack
    let report = repo
        .maintain(&MaintenanceLimits {
            loose_objects: 10,
            packs: 5,
        })
        .unwrap();
    assert!(report.ran);
    let after = packs(dir.path());
    assert_eq!(after.len(), 2, "a second pack, not one rewritten pack");
    assert!(after.contains(&first[0]), "the first pack is untouched");
    assert_eq!(loose_count(dir.path()), 0);
    assert_eq!(all_oids(dir.path()), ids);
    assert_history_readable(dir.path(), 60);
}

#[test]
fn the_repack_can_run_in_a_child_process() {
    let (dir, repo) = temp_repo("main");
    commits(&repo, dir.path(), 40);
    let ids = all_oids(dir.path());
    let report = repo
        .maintain_with_worker(Path::new(env!("CARGO_BIN_EXE_davlog")), &LOW)
        .unwrap();
    assert!(report.ran, "{report:?}");
    assert!(report.loose_removed > 0);
    assert_eq!(loose_count(dir.path()), 0);
    assert_eq!(packs(dir.path()).len(), 1);
    assert_eq!(all_oids(dir.path()), ids, "no object was lost");
    assert_history_readable(dir.path(), 40);
    // and the server's own handle can still commit afterwards
    write(dir.path(), "after.md", b"x\n");
    repo.commit_paths(&["after.md".to_string()], "after", &sig())
        .unwrap();
}

#[test]
fn a_repack_process_that_is_killed_fails_only_the_repack() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, repo) = temp_repo("main");
    commits(&repo, dir.path(), 20);
    let ids = all_oids(dir.path());
    // stands in for a worker that the kernel killed for using too much memory
    let fake = dir.path().join(".git/fake-worker.sh");
    std::fs::write(&fake, "#!/bin/sh\nkill -9 $$\n").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = repo.maintain_with_worker(&fake, &LOW).unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("killed") && text.contains("memory"), "{text}");
    assert_eq!(all_oids(dir.path()), ids, "nothing was changed");
    // the repository keeps working
    write(dir.path(), "still.md", b"x\n");
    repo.commit_paths(&["still.md".to_string()], "still", &sig())
        .unwrap();
}

#[test]
fn the_repack_process_starts_as_the_preferred_out_of_memory_victim() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, repo) = temp_repo("main");
    commits(&repo, dir.path(), 5);
    // stands in for the worker: records the score it was started with, then reports success
    let seen = dir.path().join(".git/seen-oom-score");
    let fake = dir.path().join(".git/fake-worker.sh");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\ncat /proc/self/oom_score_adj > '{}'\necho '{{\"ran\":false,\"objects\":0,\"loose_before\":0,\"packs_before\":0,\"loose_removed\":0,\"packs_removed\":0,\"consolidated\":false}}'\n",
            seen.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    repo.maintain_with_worker(&fake, &LOW).unwrap();
    let score = std::fs::read_to_string(&seen).unwrap();
    assert_eq!(score.trim(), "1000", "set before the program started");
}

/// Files under `dir` that this process still has open or mapped although they were deleted.
/// Their disk space is not freed until the process lets go of them.
fn deleted_but_held(dir: &Path) -> Vec<String> {
    let dir = dir.canonicalize().unwrap().to_string_lossy().to_string();
    let mut held = Vec::new();
    for fd in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
        if let Ok(target) = std::fs::read_link(fd.path()) {
            let target = target.to_string_lossy().to_string();
            if target.starts_with(&dir) && target.ends_with(" (deleted)") {
                held.push(format!("fd {target}"));
            }
        }
    }
    for line in std::fs::read_to_string("/proc/self/maps").unwrap().lines() {
        if line.contains(&dir) && line.ends_with(" (deleted)") {
            held.push(format!("map {line}"));
        }
    }
    held
}

/// libgit2's refresh never drops a pack that was deleted, so the server's handle kept every
/// replaced pack open, and its disk space in use, for the life of the process.
#[test]
fn after_a_consolidating_repack_no_deleted_pack_stays_open() {
    let (dir, repo) = temp_repo("main");
    for _ in 0..3 {
        commits(&repo, dir.path(), 15);
        repo.maintain(&MaintenanceLimits {
            loose_objects: 5,
            packs: 100,
        })
        .unwrap();
        // the server's own handle reads from every pack, as commits and pushes do
        assert_history_readable_through(&repo);
    }
    let before = packs(dir.path());
    assert_eq!(before.len(), 3, "{before:?}");

    let report = repo
        .maintain(&MaintenanceLimits {
            loose_objects: 100_000,
            packs: 1,
        })
        .unwrap();
    assert!(
        report.consolidated && report.packs_removed == 3,
        "{report:?}"
    );
    // keep using the handle afterwards
    assert_history_readable_through(&repo);
    write(dir.path(), "after.md", b"after\n");
    repo.commit_paths(&["after.md".to_string()], "after", &sig())
        .unwrap();
    let held = deleted_but_held(dir.path());
    assert!(
        held.is_empty(),
        "still held after the repack:\n{}",
        held.join("\n")
    );
}

/// Read every commit, tree and blob through the server's shared handle.
fn assert_history_readable_through(repo: &Repo) {
    repo.with_repository(|r| {
        let mut walk = r.revwalk().unwrap();
        walk.push_head().unwrap();
        for id in walk {
            let commit = r.find_commit(id.unwrap()).unwrap();
            commit
                .tree()
                .unwrap()
                .walk(git2::TreeWalkMode::PreOrder, |_, entry| {
                    if entry.kind() == Some(git2::ObjectType::Blob) {
                        r.find_blob(entry.id()).unwrap();
                    }
                    git2::TreeWalkResult::Ok
                })
                .unwrap();
        }
    });
}

/// git writes a pack before its index. A pack that has no index yet may belong to a `git gc`
/// a person is running; its objects are not in the snapshot, so it must not be deleted.
#[test]
fn a_pack_without_an_index_is_never_deleted() {
    let (dir, repo) = temp_repo("main");
    commits(&repo, dir.path(), 20);
    repo.maintain(&LOW).unwrap();
    let pack_dir = dir.path().join(".git/objects/pack");
    let incoming = pack_dir.join("pack-1111111111111111111111111111111111111111.pack");
    std::fs::copy(pack_dir.join(&packs(dir.path())[0]), &incoming).unwrap();
    commits(&repo, dir.path(), 20);
    let report = repo
        .maintain(&MaintenanceLimits {
            loose_objects: 5,
            packs: 0,
        })
        .unwrap();
    assert!(report.consolidated, "{report:?}");
    assert_eq!(
        report.packs_before, 1,
        "the pack without an index is not counted"
    );
    assert!(incoming.exists(), "the pack being written was left alone");
    assert_history_readable(dir.path(), 40);
}

/// A person's rebase, merge or `git gc` may be changing the object store; a repack waits.
#[test]
fn maintenance_waits_while_a_person_has_git_state() {
    let (dir, repo) = temp_repo("main");
    commits(&repo, dir.path(), 20);
    let before = loose_count(dir.path());
    for (name, is_dir) in [
        ("rebase-merge", true),
        ("index.lock", false),
        ("gc.pid", false),
    ] {
        let path = dir.path().join(".git").join(name);
        if is_dir {
            std::fs::create_dir(&path).unwrap();
        } else {
            std::fs::write(&path, "1234 host").unwrap();
        }
        let report = repo.maintain(&LOW).unwrap();
        assert!(!report.ran, "{name}: {report:?}");
        let report = repo
            .maintain_with_worker(Path::new(env!("CARGO_BIN_EXE_davlog")), &LOW)
            .unwrap();
        assert!(!report.ran, "{name}: {report:?}");
        assert_eq!(loose_count(dir.path()), before, "{name}");
        if is_dir {
            std::fs::remove_dir(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
    }
    // a gc.pid left by a git that crashed long ago does not block maintenance forever
    let stale = dir.path().join(".git/gc.pid");
    std::fs::write(&stale, "1234 host").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(13 * 3600))
        .unwrap();
    assert!(repo.maintain(&LOW).unwrap().ran);
}
