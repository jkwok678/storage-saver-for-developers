use super::*;

#[test]
fn tree_keeps_every_folder_total() {
    let root = TempDir::new();
    let a = root.0.join("a");
    let b = a.join("b");
    let c = root.0.join("c");
    fs::create_dir_all(&b).unwrap();
    fs::create_dir(&c).unwrap();
    fs::create_dir(root.0.join("empty")).unwrap();
    fs::write(root.0.join("top.bin"), vec![1u8; 16 * 1024]).unwrap();
    fs::write(a.join("x.bin"), vec![1u8; 32 * 1024]).unwrap();
    fs::write(b.join("y.bin"), vec![1u8; 64 * 1024]).unwrap();
    fs::write(c.join("z.bin"), vec![1u8; 128 * 1024]).unwrap();
    let top = file_bytes(&root.0.join("top.bin"));
    let x = file_bytes(&a.join("x.bin"));
    let y = file_bytes(&b.join("y.bin"));
    let z = file_bytes(&c.join("z.bin"));

    let tree = measure_tree(&root.0, None, &Arc::default()).unwrap();
    let size = |path: &Path| tree.size_of(tree.find(path).unwrap()).unwrap();
    assert_eq!(size(&root.0), top + x + y + z);
    assert_eq!(size(&a), x + y);
    assert_eq!(size(&b), y);
    assert_eq!(size(&c), z);
    assert_eq!(size(&root.0.join("empty")), 0);
    assert!(tree.find(&root.0.join("missing")).is_none());
    assert!(tree.find(&root.0.join("top.bin")).is_none());
    assert_eq!(tree.nodes.len(), 5);
}

#[test]
fn opening_a_scanned_folder_reads_stored_totals() {
    let root = TempDir::new();
    let a = root.0.join("a");
    let b = a.join("b");
    fs::create_dir_all(&b).unwrap();
    fs::create_dir(root.0.join("c")).unwrap();
    fs::write(a.join("x.bin"), vec![1u8; 32 * 1024]).unwrap();
    fs::write(b.join("y.bin"), vec![1u8; 64 * 1024]).unwrap();
    let x = file_bytes(&a.join("x.bin"));
    let y = file_bytes(&b.join("y.bin"));
    let stored = Mutex::new(None);

    let (top, walked) = scan(&stored, &root.0, false);
    assert_eq!(walked, vec![path_of(&root.0, "a"), path_of(&root.0, "c")]);
    assert_eq!(bytes_of(&top, "a"), x + y);

    let (inside, walked) = scan(&stored, &a, false);
    assert!(walked.is_empty(), "walked {walked:?}");
    assert_eq!(bytes_of(&inside, "b"), y);
    assert_eq!(bytes_of(&inside, "x.bin"), x);

    // A folder made since the scan is walked on its own and joins the stored tree.
    fs::create_dir(a.join("new")).unwrap();
    fs::write(a.join("new").join("n.bin"), vec![1u8; 16 * 1024]).unwrap();
    let n = file_bytes(&a.join("new").join("n.bin"));
    let (inside, walked) = scan(&stored, &a, false);
    assert_eq!(walked, vec![path_of(&a, "new")]);
    assert_eq!(bytes_of(&inside, "new"), n);
    let (top, walked) = scan(&stored, &root.0, false);
    assert!(walked.is_empty(), "walked {walked:?}");
    assert_eq!(bytes_of(&top, "a"), x + y + n);
}

#[test]
fn refresh_walks_again_and_updates_parents() {
    let root = TempDir::new();
    let a = root.0.join("a");
    let b = a.join("b");
    fs::create_dir_all(&b).unwrap();
    fs::create_dir(root.0.join("c")).unwrap();
    fs::write(b.join("y.bin"), vec![1u8; 64 * 1024]).unwrap();
    let y = file_bytes(&b.join("y.bin"));
    let stored = Mutex::new(None);
    scan(&stored, &root.0, false);

    fs::write(b.join("more.bin"), vec![1u8; 256 * 1024]).unwrap();
    let more = file_bytes(&b.join("more.bin"));
    let (stale, _) = scan(&stored, &root.0, false);
    assert_eq!(bytes_of(&stale, "a"), y);

    let (inside, walked) = scan(&stored, &a, true);
    assert_eq!(walked, vec![path_of(&a, "b")]);
    assert_eq!(bytes_of(&inside, "b"), y + more);
    let (top, walked) = scan(&stored, &root.0, false);
    assert!(walked.is_empty(), "walked {walked:?}");
    assert_eq!(bytes_of(&top, "a"), y + more);

    // The replaced copy of `a` is dropped, not kept beside the new one.
    let guard = lock(&stored);
    let tree = guard.as_ref().unwrap();
    assert_eq!(tree.root, root.0);
    assert_eq!(tree.nodes.len(), 4);
}

#[test]
fn going_up_reuses_the_folder_already_scanned() {
    let root = TempDir::new();
    let a = root.0.join("a");
    fs::create_dir_all(a.join("b")).unwrap();
    fs::create_dir(root.0.join("c")).unwrap();
    fs::write(a.join("b").join("y.bin"), vec![1u8; 64 * 1024]).unwrap();
    let y = file_bytes(&a.join("b").join("y.bin"));
    let stored = Mutex::new(None);

    scan(&stored, &a, false);
    let (top, walked) = scan(&stored, &root.0, false);
    assert_eq!(walked, vec![path_of(&root.0, "c")]);
    assert_eq!(bytes_of(&top, "a"), y);
    assert_eq!(lock(&stored).as_ref().unwrap().root, root.0);
    let (_, walked) = scan(&stored, &a, false);
    assert!(walked.is_empty(), "walked {walked:?}");
}

#[test]
fn largest_files_rank_by_size_and_skip_hard_links() {
    let root = TempDir::new();
    let nested = root.0.join("nested");
    fs::create_dir(&nested).unwrap();
    fs::write(root.0.join("small.bin"), vec![1u8; 8 * 1024]).unwrap();
    fs::write(root.0.join("medium.bin"), vec![2u8; 64 * 1024]).unwrap();
    let big = nested.join("big.bin");
    fs::write(&big, vec![3u8; 256 * 1024]).unwrap();
    fs::hard_link(&big, root.0.join("big-link.bin")).unwrap();

    let files = largest_in(&root.0, 10);
    assert_eq!(files.len(), 3, "{files:?}");
    assert_eq!(files[0].bytes, file_bytes(&big));
    assert_eq!(files[1].bytes, file_bytes(&root.0.join("medium.bin")));
    assert_eq!(files[2].bytes, file_bytes(&root.0.join("small.bin")));
    assert!(
        files[0].name == "big.bin" || files[0].name == "big-link.bin",
        "hard links should appear once, got {:?}",
        files[0]
    );

    let top = largest_in(&root.0, 2);
    assert_eq!(top.len(), 2);
    assert_eq!(top[0].bytes, file_bytes(&big));
    assert_eq!(top[1].bytes, file_bytes(&root.0.join("medium.bin")));
}

#[test]
fn trash_moves_items_with_collision_suffix_and_updates_stored_totals() {
    let root = TempDir::new();
    let trash = TempDir::new();
    let cache = root.0.join("cache");
    let keep_dir = root.0.join("keep");
    fs::create_dir(&cache).unwrap();
    fs::create_dir(&keep_dir).unwrap();
    let junk = cache.join("junk.bin");
    let kept = keep_dir.join("kept.bin");
    fs::write(&junk, vec![4u8; 128 * 1024]).unwrap();
    fs::write(&kept, vec![5u8; 64 * 1024]).unwrap();
    let junk_bytes = file_bytes(&junk);
    let kept_bytes = file_bytes(&kept);

    let stored = Mutex::new(None);
    scan(&stored, &root.0, false);
    let stored_largest = Mutex::new(vec![
        LargestFile {
            name: "junk.bin".into(),
            path: junk.to_string_lossy().into_owned(),
            bytes: junk_bytes,
        },
        LargestFile {
            name: "kept.bin".into(),
            path: kept.to_string_lossy().into_owned(),
            bytes: kept_bytes,
        },
    ]);

    // Pre-populate a colliding name in trash
    fs::create_dir(trash.0.join("cache")).unwrap();

    let outcome =
        trash_path_into(&cache, &trash.0, &stored, &stored_largest, move_plainly).unwrap();
    assert_eq!(outcome.freed_bytes, junk_bytes);
    assert!(outcome.trash_path.ends_with("cache 2"));
    assert!(!cache.exists());

    // Stored tree should reflect that `cache` is gone and root total is now just `kept_bytes`.
    let tree_guard = lock(&stored);
    let tree = tree_guard.as_ref().unwrap();
    assert!(tree.find(&cache).is_none());
    assert_eq!(tree.size_of(0).unwrap(), kept_bytes);
    drop(tree_guard);

    // Stored largest files should no longer contain files from the trashed folder.
    let remaining = lock(&stored_largest);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].name, "kept.bin");
}

#[test]
fn trashing_the_stored_root_forgets_the_tree() {
    let root = TempDir::new();
    let trash = TempDir::new();
    let folder = root.0.join("folder");
    fs::create_dir_all(folder.join("inner")).unwrap();
    fs::write(folder.join("inner/a.bin"), vec![1u8; 4096]).unwrap();
    let stored = Mutex::new(None);
    scan(&stored, &folder, false);
    assert!(lock(&stored).is_some());

    trash_path_into(
        &folder,
        &trash.0,
        &stored,
        &Mutex::new(Vec::new()),
        move_plainly,
    )
    .unwrap();
    assert!(lock(&stored).is_none());
}

#[test]
fn ranked_folders_keep_the_largest_in_order() {
    let data = std::env::temp_dir().join("data");
    let mut tree = Tree::new(data.clone());
    for (index, own) in [5u64, 50, 20, 40].into_iter().enumerate() {
        let id = tree.add_child(0, format!("f{index}").into());
        tree.nodes[id as usize].own = own;
    }
    tree.roll_up();
    let top = ranked_folders(&tree, 2, 10, |id| tree.nodes[id as usize].own);
    let paths: Vec<&str> = top.iter().map(|item| item.path.as_str()).collect();
    let expected = [data.join("f1"), data.join("f3")];
    let expected: Vec<String> = expected
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    assert_eq!(paths, expected);
}

#[test]
fn largest_pruning_keeps_sibling_with_same_prefix() {
    let root = TempDir::new();
    let trash = TempDir::new();
    let cache = root.0.join("cache");
    let sibling = root.0.join("cache2");
    fs::create_dir(&cache).unwrap();
    fs::create_dir(&sibling).unwrap();
    let junk = cache.join("junk.bin");
    let kept = sibling.join("kept.bin");
    fs::write(&junk, vec![4u8; 4096]).unwrap();
    fs::write(&kept, vec![5u8; 4096]).unwrap();
    let stored_largest = Mutex::new(vec![
        LargestFile {
            name: "junk.bin".into(),
            path: junk.to_string_lossy().into_owned(),
            bytes: 4096,
        },
        LargestFile {
            name: "kept.bin".into(),
            path: kept.to_string_lossy().into_owned(),
            bytes: 4096,
        },
    ]);

    trash_path_into(
        &cache,
        &trash.0,
        &Mutex::new(None),
        &stored_largest,
        move_plainly,
    )
    .unwrap();

    let remaining = lock(&stored_largest);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].name, "kept.bin");
}

#[test]
fn stored_slots_are_per_volume() {
    let root = TempDir::new();
    assert!(std::ptr::eq(
        stored_for(&root.0),
        stored_for(&root.0.join("inside"))
    ));
    #[cfg(target_os = "macos")]
    assert!(std::ptr::eq(
        stored_for(Path::new("/")),
        stored_for(Path::new("/tmp"))
    ));
}

#[test]
fn volumes_are_listed_as_folders_with_their_used_space() {
    let volume = Volume {
        path: PathBuf::from("/disk"),
        label: "Data Disk".into(),
        total: 1000,
        available: 400,
        error: None,
    };
    let entry = volume_entry(&volume);
    assert_eq!(entry.name, "Data Disk");
    assert_eq!(entry.path, "/disk");
    assert!(entry.is_dir);
    assert_eq!(entry.bytes, Some(600));
    assert_eq!(entry.modified, None);
    assert_eq!(entry.error, None);

    let broken = Volume {
        error: Some("Not ready".into()),
        total: 0,
        available: 0,
        ..volume
    };
    let entry = volume_entry(&broken);
    assert_eq!(entry.bytes, Some(0));
    assert_eq!(entry.error.as_deref(), Some("Not ready"));
}

#[test]
fn listing_the_top_level_stores_nothing() {
    let mut events = Vec::new();
    scan_virtual_root(|event| {
        events.push(event);
        true
    });
    assert!(matches!(
        events.as_slice(),
        [ScanEvent::Started { .. }, ScanEvent::Done]
    ));
    assert!(STORED.iter().all(|slot| lock(slot).is_none()));
}

#[test]
fn link_set_shards_and_deduplicates_keys() {
    let set = super::walk::LinkSet::new();
    for i in 0..128u64 {
        assert!(set.insert((1, i)));
        assert!(!set.insert((1, i)));
        assert!(set.insert((2, i)));
    }
}

#[test]
fn ranked_totals_leave_out_wrappers_of_one_big_folder() {
    let data = std::env::temp_dir().join("data");
    let mut tree = Tree::new(data.clone());
    let users = tree.add_child(0, "Users".into());
    let me = tree.add_child(users, "me".into());
    for (name, own) in [("Movies", 600), ("Library", 400)] {
        let id = tree.add_child(me, name.into());
        tree.nodes[id as usize].own = own;
    }
    tree.roll_up();
    let top = ranked_totals(&tree, 10);
    let paths: Vec<PathBuf> = top.iter().map(|item| PathBuf::from(&item.path)).collect();
    let me = data.join("Users").join("me");
    assert_eq!(paths, [me.clone(), me.join("Movies"), me.join("Library")]);
}

#[test]
fn credentials_cannot_be_trashed() {
    let home = platform::home_dir().unwrap();
    assert!(is_protected_path(&home.join(".ssh")));
    assert!(is_protected_path(&home.join(".SSH").join("id_ed25519")));
    assert!(!is_protected_path(&home.join(".ssh-backup")));
}

#[test]
fn holds_credentials_under_blocks_ancestors_descendants_and_env_overrides() {
    use super::trash::{
        android_credential_paths, extra_credential_paths, hf_credential_paths,
        holds_credentials_under,
    };

    let home = if cfg!(windows) {
        PathBuf::from("C:\\Users\\me")
    } else {
        PathBuf::from("/Users/me")
    };
    let custom_codex = if cfg!(windows) {
        PathBuf::from("C:\\custom\\codex")
    } else {
        PathBuf::from("/opt/custom-codex")
    };
    let custom_claude = if cfg!(windows) {
        PathBuf::from("C:\\custom\\claude")
    } else {
        PathBuf::from("/opt/custom-claude")
    };
    let custom_pi = if cfg!(windows) {
        PathBuf::from("C:\\custom\\pi")
    } else {
        PathBuf::from("/opt/custom-pi")
    };
    let custom_android = if cfg!(windows) {
        PathBuf::from("C:\\custom\\android")
    } else {
        PathBuf::from("/opt/custom-android")
    };
    let mut extra =
        extra_credential_paths(Some(&custom_codex), Some(&custom_claude), Some(&custom_pi));
    extra.extend(android_credential_paths(&custom_android));
    let custom_hf = custom_android.with_file_name("custom-hf");
    extra.extend(hf_credential_paths(&custom_hf));

    // Ancestors and protected AI/tool directories under home
    for rel in [
        ".config",
        ".codex",
        ".claude",
        ".t3",
        ".t3/userdata",
        ".local",
        ".local/share",
        ".local/share/opencode",
        ".docker",
        ".cursor",
        ".gemini",
        ".pi",
        ".pi/agent",
        ".android",
        ".ollama",
        ".cache/huggingface",
    ] {
        assert!(
            holds_credentials_under(&home.join(rel), Some(&home), &extra),
            "ancestor should be blocked: {rel}"
        );
    }

    // Trailing slash and case-insensitivity
    let codex_trailing = format!("{}/", home.join(".CODEX").display());
    assert!(holds_credentials_under(
        Path::new(&codex_trailing),
        Some(&home),
        &extra
    ));

    // Descendants inside protected credential files/dirs
    for rel in [
        ".codex/auth.json",
        ".codex/memories/summary.md",
        ".claude/skills/my-skill/SKILL.md",
        ".t3/userdata/secrets/token",
        ".local/share/opencode/auth.json",
        ".docker/config.json",
        ".android/debug.keystore",
        ".android/adbkey",
        ".android/adbkey.pub",
        ".ollama/id_ed25519",
        ".cache/huggingface/token",
        ".cache/huggingface/stored_tokens",
    ] {
        assert!(
            holds_credentials_under(&home.join(rel), Some(&home), &extra),
            "descendant should be blocked: {rel}"
        );
    }

    // Env-override custom directories (ancestors + protected files + descendants)
    for path in [
        custom_codex.clone(),
        custom_codex.join("auth.json"),
        custom_codex.join("sqlite/db"),
        custom_claude.clone(),
        custom_claude.join("settings.json"),
        custom_claude.join("plugins/foo"),
        custom_pi.clone(),
        custom_pi.join("auth.json"),
        custom_android.clone(),
        custom_android.join("debug.keystore"),
        custom_android.join("adbkey"),
        custom_hf.clone(),
        custom_hf.join("token"),
    ] {
        assert!(
            holds_credentials_under(&path, Some(&home), &extra),
            "env override path should be blocked: {}",
            path.display()
        );
    }

    // Sibling prefixes and safe/review children are NOT blocked
    for path in [
        home.join(".ssh-backup"),
        home.join(".codex-old"),
        home.join(".codex/.tmp"),
        home.join(".t3/userdata/logs/old.log"),
        home.join(".claude/projects/proj/old.jsonl"),
        custom_codex.with_file_name("custom-codex-old"),
        custom_codex.join(".tmp"),
        custom_claude.join("projects/proj/old.jsonl"),
        home.join(".android/build-cache"),
        home.join(".android/cache"),
        home.join(".android/avd/Pixel_8.avd"),
        custom_android.join("cache"),
        home.join(".ollama/models"),
        home.join(".cache/huggingface/hub/models--org--name"),
        custom_hf.join("hub"),
    ] {
        assert!(
            !holds_credentials_under(&path, Some(&home), &extra),
            "path should not be blocked: {}",
            path.display()
        );
    }
}

#[test]
fn claude_memory_and_the_folders_holding_it_are_protected() {
    use super::trash::holds_claude_memory;

    let temp = TempDir::new();
    let claude = temp.0.join("claude");
    let projects = claude.join("projects");
    let with = projects.join("with-memory");
    let without = projects.join("without");
    fs::create_dir_all(with.join("memory")).unwrap();
    fs::create_dir_all(with.join("session")).unwrap();
    fs::create_dir_all(&without).unwrap();
    fs::write(with.join("t.jsonl"), b"{}").unwrap();
    let dirs = [claude.clone()];

    for path in [
        temp.0.clone(),
        claude.clone(),
        projects.clone(),
        with.clone(),
        with.join("memory"),
        with.join("Memory").join("MEMORY.md"),
        with.join("memory").join("topic.md"),
    ] {
        assert!(holds_claude_memory(&path, &dirs), "{}", path.display());
    }
    for path in [
        with.join("t.jsonl"),
        with.join("session"),
        without.clone(),
        claude.join("cache"),
        temp.0.join("claude-old"),
    ] {
        assert!(!holds_claude_memory(&path, &dirs), "{}", path.display());
    }

    fs::remove_dir_all(with.join("memory")).unwrap();
    assert!(!holds_claude_memory(&projects, &dirs));
    assert!(!holds_claude_memory(&with, &dirs));
}

#[test]
fn ai_tool_sign_ins_and_settings_cannot_be_trashed() {
    let home = platform::home_dir().unwrap();
    for path in [
        home.join(".gemini").join("oauth_creds.json"),
        home.join(".gemini").join("google_accounts.json"),
        home.join(".gemini").join("settings.json"),
        home.join(".config").join("opencode").join("opencode.json"),
    ] {
        assert!(is_protected_path(&path), "{}", path.display());
    }
}

#[test]
fn docker_disk_images_are_protected() {
    use super::trash::is_protected_docker_image;

    let windows_vhdx = if cfg!(windows) {
        "C:\\Users\\me\\AppData\\Local\\Docker\\wsl\\disk\\docker_data.vhdx"
    } else {
        "/Users/me/AppData/Local/Docker/wsl/disk/docker_data.vhdx"
    };
    for path in [
        "/Users/me/Library/Containers/com.docker.docker/Data/vms/0/data/Docker.raw",
        "/tmp/docker.raw",
        "/tmp/DOCKER.RAW/",
        windows_vhdx,
        "/mnt/Docker_Data.VHDX",
    ] {
        assert!(is_protected_docker_image(Path::new(path)), "{path}");
    }
    for path in [
        "/Users/me/Downloads/docker.raw.bak",
        "/Users/me/Downloads/ubuntu.vhdx",
        "/Users/me/projects/docker",
    ] {
        assert!(!is_protected_docker_image(Path::new(path)), "{path}");
    }
}

#[test]
fn ai_sqlite_files_are_protected_only_in_live_dirs() {
    use super::trash::is_protected_ai_sqlite;

    let home = if cfg!(windows) {
        PathBuf::from("C:\\Users\\me")
    } else {
        PathBuf::from("/Users/me")
    };
    let custom_codex = if cfg!(windows) {
        PathBuf::from("C:\\custom\\codex")
    } else {
        PathBuf::from("/opt/custom-codex")
    };

    for path in [
        home.join(".codex/state.sqlite"),
        home.join(".codex/state.sqlite-wal"),
        home.join(".codex/state.sqlite-shm"),
        home.join(".codex/state.sqlite-journal"),
        home.join(".CODEX/STATE.SQLITE-WAL"),
        home.join(".t3/userdata/statev2.sqlite"),
        home.join(".t3/userdata/statev2.sqlite-wal"),
        home.join(".local/share/opencode/extra.sqlite"),
        home.join(".local/share/opencode/extra.sqlite-shm"),
        custom_codex.join("threads.sqlite"),
        custom_codex.join("threads.sqlite-journal"),
    ] {
        assert!(
            is_protected_ai_sqlite(&path, Some(&home), Some(&custom_codex)),
            "sqlite should be protected: {}",
            path.display()
        );
    }

    for path in [
        home.join("projects/app/dev.sqlite"),
        home.join("projects/app/dev.sqlite-wal"),
        home.join(".codex/nested/cache.sqlite"),
        home.join(".codex/notes.txt"),
        home.join(".t3/userdata/logs/app.log"),
        custom_codex.join("sub/other.sqlite"),
    ] {
        assert!(
            !is_protected_ai_sqlite(&path, Some(&home), Some(&custom_codex)),
            "sqlite should not be protected: {}",
            path.display()
        );
    }
}

#[test]
fn notable_size_from_the_system_beats_a_walk() {
    let root = TempDir::new();
    fs::write(root.0.join("a.bin"), vec![1u8; 64 * 1024]).unwrap();
    let item = |path: &Path, measure, bytes| {
        notable_item(Notable {
            path: path.to_path_buf(),
            label: "Bin".into(),
            measure,
            bytes,
        })
        .map(|item| item.bytes)
    };
    assert_eq!(item(&root.0, true, Some(7)), Some(7));
    assert_eq!(
        item(&root.0, true, None),
        Some(file_bytes(&root.0.join("a.bin")))
    );
    assert_eq!(item(&root.0, false, None), None);
    assert_eq!(
        item(&root.0, true, Some(0)),
        None,
        "an empty bin is left out"
    );
    assert_eq!(item(&root.0.join("missing"), true, Some(7)), None);
}
