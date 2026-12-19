use super::*;

const MARKDOWN: &str = "---\nname: example\ndescription: Test package\n---\nInstructions.\n";

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("mcpi-push-{}-{name}", std::process::id()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn load(path: &Path, warn: impl FnMut(String)) -> Result<Files, String> {
    let (mut folders, errors) = scan(path)?;
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(folders.len(), 1);
    package(folders.pop().unwrap(), warn)
}

#[test]
fn folder_and_direct_markdown_include_nested_references() {
    let f = Fixture::new("single");
    f.write("SKILL.md", MARKDOWN);
    f.write("references/nested/guide.md", "guide\r\n");
    for path in [&f.0, &f.0.join("SKILL.md")] {
        let files = load(path, |msg| panic!("{msg}")).unwrap();
        assert_eq!(
            files,
            Files::from([
                ("SKILL.md".into(), MARKDOWN.into()),
                ("references/nested/guide.md".into(), "guide\r\n".into()),
            ])
        );
    }
}

#[test]
fn batch_uses_nearest_root_and_orders_by_folder_name() {
    let f = Fixture::new("batch");
    for root in [
        "z",
        "z/references/child",
        "other/a",
        ".hidden",
        "target",
        "x/node_modules",
    ] {
        f.write(&format!("{root}/SKILL.md"), MARKDOWN);
    }
    f.write("non-skill/notes.md", "outside");
    f.write("z/.git/HEAD", "hidden");
    f.write("z/references/.hidden.md", "hidden");
    f.write("z/references/child/references/note.txt", "child");
    f.write("z/README.md", "unsupported");
    let (folders, errors) = scan(&f.0).unwrap();
    assert!(errors.is_empty());
    let names: Vec<_> = folders
        .iter()
        .map(|f| f.root.file_name().unwrap().to_str().unwrap())
        .collect();
    assert_eq!(names, ["a", "child", "z"]);
    let mut warnings = Vec::new();
    let sizes: Vec<_> = folders
        .into_iter()
        .map(|f| package(f, |w| warnings.push(w)).unwrap().len())
        .collect();
    assert_eq!(sizes, [1, 2, 1]);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("README.md"));
    assert_eq!(load(&f.0.join("z/SKILL.md"), |_| {}).unwrap().len(), 1);
}

#[test]
fn size_and_count_limits_accept_boundary_and_reject_overflow() {
    let f = Fixture::new("limits");
    let md = format!("{MARKDOWN}{}", "a".repeat(MAX_MARKDOWN - MARKDOWN.len()));
    f.write("SKILL.md", &md);
    for i in 1..MAX_REFERENCES {
        f.write(&format!("references/{i}.txt"), "");
    }
    let remaining = MAX_PACKAGE - MAX_MARKDOWN;
    f.write("references/large.txt", vec![b'b'; remaining]);
    let load = || load(&f.0, |msg| panic!("{msg}"));
    assert_eq!(load().unwrap().len(), 21);
    f.write("references/large.txt", vec![b'b'; remaining + 1]);
    assert!(load().unwrap_err().contains("2 MiB"));
    f.write("references/large.txt", "");
    f.write("references/extra.md", "");
    assert!(load().unwrap_err().contains("20 references"));
    f.write("SKILL.md", format!("{md}a"));
    assert!(load().unwrap_err().contains("128 KiB"));
}

#[test]
fn binary_and_invalid_utf8_references_warn_and_are_skipped() {
    let f = Fixture::new("binary");
    f.write("SKILL.md", MARKDOWN);
    f.write("references/invalid.txt", [0xff]);
    f.write("references/binary.md", b"ok\0binary");
    let mut warnings = Vec::new();
    assert_eq!(load(&f.0, |w| warnings.push(w)).unwrap().len(), 1);
    assert_eq!(warnings.len(), 2);
    for name in ["invalid.txt", "binary.md"] {
        assert!(
            warnings
                .iter()
                .any(|w| w.contains(name) && w.contains("binary or non-UTF-8"))
        );
    }
    f.write("SKILL.md", [0xff]);
    assert!(load(&f.0, |_| {}).unwrap_err().contains("SKILL.md"));
}

#[tokio::test]
async fn publish_sends_bearer_and_options_and_surfaces_server_errors() {
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    use serde_json::{Value, json};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/api/gateway/skills/publish",
        listener.local_addr().unwrap()
    );
    let server = Router::new().route("/api/gateway/skills/publish", post(|headers: HeaderMap, Json(body): Json<Value>| async move {
        if headers["Authorization"] != "Bearer test-key" {
            return (StatusCode::UNAUTHORIZED, Json(json!({"error": "Invalid key"})));
        }
        assert_eq!(body["files"]["SKILL.md"], MARKDOWN);
        if body["assign"] == false {
            assert!(body.get("allow_proposals").is_none());
            return (StatusCode::BAD_REQUEST, Json(json!({"error": "Bad package"})));
        }
        assert_eq!(body["allow_proposals"], true);
        (StatusCode::OK, Json(json!({"id":"example","name":"example","version":1,"created":true,"assigned":true})))
    }));
    let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let files = Files::from([("SKILL.md".into(), MARKDOWN.into())]);
    let client = reqwest::Client::new();
    let send = |key, assign, allow_proposals| {
        publish(
            &client,
            &url,
            key,
            PublishRequest {
                files: &files,
                assign,
                allow_proposals,
            },
        )
    };
    let result = send("test-key", true, Some(true)).await.unwrap();
    assert!(result.created && result.assigned);
    assert_eq!(result.version, 1);
    for (key, code, msg) in [
        ("bad-key", "401", "Invalid key"),
        ("test-key", "400", "Bad package"),
    ] {
        let error = send(key, false, None).await.err().unwrap();
        assert!(error.contains(code) && error.contains(msg), "{error}");
    }
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
}
