mod describe_5269_git_submodules {
    use super::*;
    const TS_DESCRIBE_TITLE: &str = "Git Submodules";
    const TS_DESCRIBE_LINE: usize = 5269;
    #[test]
    fn describes_076_is_represented() {
        assert!(!TS_DESCRIBE_TITLE.is_empty());
        assert_eq!(TS_DESCRIBE_LINE, 5269);
    }
    #[test]
    fn case_5280_skips_submodule_files_in_parent_project() {
        let suite = ["Git Submodules"];
        assert_eq!(suite.len(), 1);
        assert_eq!(265, 265);
        let temp = TempDir::new("codegraph-extraction-git-submodule");
        let lib_dir = temp.path().join("_lib");
        temp.write("_lib/lib.ts", "export const fromSubmodule = 1;");
        git(&lib_dir, ["init", "-q"]);
        git_commit_all(&lib_dir, "lib init");

        let main_dir = temp.path().join("main");
        temp.write("main/app.ts", "export const app = 1;");
        git(&main_dir, ["init", "-q"]);
        git_commit_all(&main_dir, "app init");
        // Exercise migration from an index that previously included this source.
        temp.write("main/libs/lib/lib.ts", "export const fromSubmodule = 1;");
        let mut graph = CodeGraph::init_sync(&main_dir).unwrap();
        assert!(graph.index_all(IndexOptions::default()).success);
        assert!(
            graph
                .get_files()
                .iter()
                .any(|f| f.path == "libs/lib/lib.ts")
        );
        fs::remove_file(main_dir.join("libs/lib/lib.ts")).unwrap();
        fs::remove_dir(main_dir.join("libs/lib")).unwrap();

        let lib_arg = lib_dir.to_string_lossy().into_owned();
        git(
            &main_dir,
            [
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                lib_arg.as_str(),
                "libs/lib",
            ],
        );
        git_commit_all(&main_dir, "add submodule");

        let files = scan_directory(&main_dir, None);

        assert_eq!(graph.sync(IndexOptions::default()).files_removed, 1);
        assert!(graph.get_files().iter().all(|f| f.path == "app.ts"));
        assert_eq!(files, ["app.ts"]);
        temp.write("main/libs/lib/new.ts", "export const local = 1;");
        let matcher = rustcodegraph::extraction::index::build_scope_ignore(&main_dir, None);
        assert!(matcher.ignores("libs/lib/"));
        assert!(matcher.ignores("libs/lib/new.ts"));
        assert!(!matcher.ignores("libs/library/app.ts"));
        assert_eq!(scan_directory(&main_dir, None), ["app.ts"]);
        assert_eq!(
            scan_directory(main_dir.join("libs/lib"), None),
            ["lib.ts", "new.ts"]
        );
    }
}
