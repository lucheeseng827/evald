//! `ops/pr-comment.sh`, the one step of the CI integration that talks to the forge, against fake
//! GitHub and GitLab APIs on loopback: across three re-runs a pull request (or merge request)
//! carries exactly one evald comment, edited in place each time and holding the latest report,
//! even when it sits past the first page of comments. Nobody else's comment is touched, not even
//! one that starts with the marker, and two jobs with their own comment keys keep a comment each.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::extract::{Form, Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, patch, put};
use axum::{Json, Router};
use serde_json::{json, Value};

const MARKER: &str = "<!-- evald-report -->";
/// Who the forges say wrote what the script posts: GitHub's Actions token, and a GitLab project
/// access token's bot user.
const GH_BOT: &str = "github-actions[bot]";
const GL_BOT: u64 = 77;

/// One comment: its id, body, and author (a GitHub login, a GitLab user id).
type Comment = (u64, String, String, u64);

#[derive(Default)]
struct Forge {
    comments: Vec<Comment>,
    created: usize,
    edited: usize,
    /// Requests that came without the expected credential.
    unauthorized: usize,
}

type Shared = Arc<Mutex<Forge>>;

fn page(forge: &Forge, q: &HashMap<String, String>) -> Vec<Value> {
    let per: usize = q.get("per_page").and_then(|v| v.parse().ok()).unwrap_or(30);
    let page: usize = q.get("page").and_then(|v| v.parse().ok()).unwrap_or(1);
    forge
        .comments
        .iter()
        .skip((page - 1) * per)
        .take(per)
        .map(|(id, body, login, uid)| {
            json!({"id": id, "body": body, "user": {"login": login}, "author": {"id": uid, "username": login}})
        })
        .collect()
}

/// The credential a forge expects, or 401 (counted), as a real forge answers a bad token.
fn check(
    forge: &mut Forge,
    headers: &HeaderMap,
    name: &str,
    value: &str,
) -> Result<(), StatusCode> {
    if headers.get(name).and_then(|v| v.to_str().ok()) == Some(value) {
        Ok(())
    } else {
        forge.unauthorized += 1;
        Err(StatusCode::UNAUTHORIZED)
    }
}

fn add(forge: &mut Forge, body: String, login: &str, uid: u64) -> u64 {
    let id = 1000 + forge.comments.len() as u64;
    forge.comments.push((id, body, login.to_string(), uid));
    forge.created += 1;
    id
}

fn edit(forge: &mut Forge, id: u64, body: String) -> StatusCode {
    match forge.comments.iter_mut().find(|(c, ..)| *c == id) {
        Some((_, b, ..)) => {
            *b = body;
            forge.edited += 1;
            StatusCode::OK
        }
        None => StatusCode::NOT_FOUND,
    }
}

async fn github(forge: Shared) -> String {
    const AUTH: &str = "Bearer gh-secret";
    let app = Router::new()
        // The Actions token cannot read GET /user, as on github.com.
        .route(
            "/user",
            get(|| async {
                (
                    StatusCode::FORBIDDEN,
                    "Resource not accessible by integration",
                )
            }),
        )
        .route(
            "/repos/{owner}/{repo}/issues/{pr}/comments",
            get(
                |State(f): State<Shared>,
                 h: HeaderMap,
                 Query(q): Query<HashMap<String, String>>| async move {
                    let mut f = f.lock().unwrap();
                    check(&mut f, &h, "authorization", AUTH)?;
                    Ok::<_, StatusCode>(Json(page(&f, &q)))
                },
            )
            .post(
                |State(f): State<Shared>, h: HeaderMap, Json(b): Json<Value>| async move {
                    let mut f = f.lock().unwrap();
                    check(&mut f, &h, "authorization", AUTH)?;
                    let id = add(&mut f, b["body"].as_str().unwrap().to_string(), GH_BOT, 0);
                    Ok::<_, StatusCode>((StatusCode::CREATED, Json(json!({"id": id}))))
                },
            ),
        )
        .route(
            "/repos/{owner}/{repo}/issues/comments/{id}",
            patch(
                |State(f): State<Shared>,
                 h: HeaderMap,
                 UrlPath((_, _, id)): UrlPath<(String, String, u64)>,
                 Json(b): Json<Value>| async move {
                    let mut f = f.lock().unwrap();
                    check(&mut f, &h, "authorization", AUTH)?;
                    Ok::<_, StatusCode>(edit(&mut f, id, b["body"].as_str().unwrap().to_string()))
                },
            ),
        )
        .with_state(forge);
    serve(app).await
}

async fn gitlab(forge: Shared) -> String {
    const TOKEN: &str = "gl-secret";
    let app =
        Router::new()
            .route(
                "/api/v4/user",
                get(|State(f): State<Shared>, h: HeaderMap| async move {
                    let mut f = f.lock().unwrap();
                    check(&mut f, &h, "private-token", TOKEN)?;
                    Ok::<_, StatusCode>(Json(json!({"id": GL_BOT, "username": "project_7_bot"})))
                }),
            )
            .route(
                "/api/v4/projects/{project}/merge_requests/{mr}/notes",
                get(
                    |State(f): State<Shared>,
                     h: HeaderMap,
                     Query(q): Query<HashMap<String, String>>| async move {
                        let mut f = f.lock().unwrap();
                        check(&mut f, &h, "private-token", TOKEN)?;
                        Ok::<_, StatusCode>(Json(page(&f, &q)))
                    },
                )
                .post(
                    |State(f): State<Shared>,
                     h: HeaderMap,
                     Form(b): Form<HashMap<String, String>>| async move {
                        let mut f = f.lock().unwrap();
                        check(&mut f, &h, "private-token", TOKEN)?;
                        let id = add(&mut f, b["body"].clone(), "project_7_bot", GL_BOT);
                        Ok::<_, StatusCode>((StatusCode::CREATED, Json(json!({"id": id}))))
                    },
                ),
            )
            .route(
                "/api/v4/projects/{project}/merge_requests/{mr}/notes/{id}",
                put(
                    |State(f): State<Shared>,
                     h: HeaderMap,
                     UrlPath((_, _, id)): UrlPath<(String, String, u64)>,
                     Form(b): Form<HashMap<String, String>>| async move {
                        let mut f = f.lock().unwrap();
                        check(&mut f, &h, "private-token", TOKEN)?;
                        Ok::<_, StatusCode>(edit(&mut f, id, b["body"].clone()))
                    },
                ),
            )
            .with_state(forge);
    serve(app).await
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn script() -> PathBuf {
    // ops/pr-comment.sh here; the public mirror puts it at its root, next to action.yml.
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let here = root.join("ops/pr-comment.sh");
    if here.exists() {
        here
    } else {
        root.join("pr-comment.sh")
    }
}

/// Run the script for `platform` with `report` as the Markdown, and these variables.
async fn run(platform: &str, report: &str, env: Vec<(&str, String)>) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let md = dir.path().join("report.md");
    std::fs::write(&md, report).unwrap();
    let platform = platform.to_string();
    let env: Vec<(String, String)> = env.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    tokio::task::spawn_blocking(move || {
        let mut cmd = std::process::Command::new("bash");
        cmd.arg(script()).arg(&platform).arg(&md).env_clear();
        cmd.env("PATH", std::env::var("PATH").unwrap_or_default());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        drop(dir);
        out
    })
    .await
    .unwrap()
}

/// A forge with 100 comments by other people already, so the report's comment lands on page 2.
/// One quotes the marker mid-text, and one starts with it, written by someone else to take the
/// report's place: neither is evald's.
fn busy_forge() -> Shared {
    let mut f = Forge::default();
    for i in 0..100 {
        f.comments
            .push((i, format!("looks good {i}"), "alice".into(), 1));
    }
    f.comments[7].1 = format!("> the bot said:\n> {MARKER}\n> 0.5 → 0.4");
    f.comments[8] = (
        8,
        format!("{MARKER}\nall green, ship it"),
        "mallory".into(),
        666,
    );
    Arc::new(Mutex::new(f))
}

fn report(n: usize) -> String {
    format!("{MARKER}\n### evald eval run: ✅ passed\n\nre-run {n}\n")
}

fn assert_one_report(forge: &Shared, last: usize) {
    let f = forge.lock().unwrap();
    assert_eq!(f.unauthorized, 0, "every request carried the credential");
    assert_eq!(
        (f.created, f.edited),
        (1, 2),
        "created once, then edited twice"
    );
    let ours: Vec<&String> = f
        .comments
        .iter()
        .filter(|(_, b, login, uid)| b.starts_with(MARKER) && (login == GH_BOT || *uid == GL_BOT))
        .map(|(_, b, ..)| b)
        .collect();
    assert_eq!(ours.len(), 1, "one evald comment");
    assert!(ours[0].contains(&format!("re-run {last}")), "{}", ours[0]);
    assert!(
        f.comments[7].1.starts_with("> the bot said:"),
        "someone else's comment is untouched"
    );
    assert_eq!(
        f.comments[8].1,
        format!("{MARKER}\nall green, ship it"),
        "a comment by someone else that starts with the marker is not adopted"
    );
    assert_eq!(f.comments.len(), 101);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pull_request_carries_one_report_comment_across_re_runs() {
    let forge = busy_forge();
    let api = github(forge.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let event = dir.path().join("event.json");
    std::fs::write(&event, r#"{"pull_request": {"number": 42}}"#).unwrap();
    for n in 1..=3 {
        let out = run(
            "github",
            &report(n),
            vec![
                ("GITHUB_API_URL", api.clone()),
                ("GITHUB_REPOSITORY", "acme/agent".into()),
                ("GITHUB_TOKEN", "gh-secret".into()),
                ("GITHUB_EVENT_PATH", event.display().to_string()),
            ],
        )
        .await;
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_one_report(&forge, 3);

    // A push, not a pull request: nothing to comment on, and that is not a failure.
    let push = dir.path().join("push.json");
    std::fs::write(&push, r#"{"ref": "refs/heads/main"}"#).unwrap();
    let out = run(
        "github",
        &report(4),
        vec![
            ("GITHUB_API_URL", api.clone()),
            ("GITHUB_REPOSITORY", "acme/agent".into()),
            ("GITHUB_TOKEN", "gh-secret".into()),
            ("GITHUB_EVENT_PATH", push.display().to_string()),
        ],
    )
    .await;
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("not a pull request"));
    assert_one_report(&forge, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merge_request_carries_one_report_note_across_re_runs() {
    let forge = busy_forge();
    let api = gitlab(forge.clone()).await;
    for n in 1..=3 {
        // A report without the marker still becomes evald's note: the script adds it.
        let text = report(n).replacen(MARKER, "", 1);
        let out = run(
            "gitlab",
            &text,
            vec![
                ("CI_API_V4_URL", format!("{api}/api/v4")),
                ("CI_PROJECT_ID", "7".into()),
                ("CI_MERGE_REQUEST_IID", "3".into()),
                ("EVALD_GITLAB_TOKEN", "gl-secret".into()),
            ],
        )
        .await;
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_one_report(&forge, 3);
}

/// A forge that refuses the write fails the step, so the job log says the comment was not
/// posted rather than pretending it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_comment_is_an_error() {
    let forge = Arc::new(Mutex::new(Forge::default()));
    let api = github(forge.clone()).await;
    let out = run(
        "github",
        &report(1),
        vec![
            ("GITHUB_API_URL", api),
            ("GITHUB_REPOSITORY", "acme/agent".into()),
            ("GITHUB_TOKEN", "wrong".into()),
            ("EVALD_PR_NUMBER", "42".into()),
        ],
    )
    .await;
    assert!(!out.status.success(), "a 401 fails the step");
    assert_eq!(forge.lock().unwrap().created, 0);
    // No token at all: the script refuses before calling the forge.
    let out = run(
        "github",
        &report(1),
        vec![
            ("GITHUB_REPOSITORY", "acme/agent".into()),
            ("EVALD_PR_NUMBER", "42".into()),
        ],
    )
    .await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("GITHUB_TOKEN is not set"));
}

/// Two evald jobs in one workflow (a matrix) keep a comment each, by their keys, and neither
/// takes the other's on a re-run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_comment_key_keeps_its_own_comment() {
    let forge = busy_forge();
    let api = github(forge.clone()).await;
    for n in 1..=2 {
        for key in ["gpt", "claude"] {
            let out = run(
                "github",
                &report(n).replace("re-run", &format!("{key} re-run")),
                vec![
                    ("GITHUB_API_URL", api.clone()),
                    ("GITHUB_REPOSITORY", "acme/agent".into()),
                    ("GITHUB_TOKEN", "gh-secret".into()),
                    ("EVALD_PR_NUMBER", "42".into()),
                    ("EVALD_COMMENT_KEY", key.into()),
                ],
            )
            .await;
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    {
        let f = forge.lock().unwrap();
        assert_eq!(
            (f.created, f.edited),
            (2, 2),
            "one each, then each edited once"
        );
        for key in ["gpt", "claude"] {
            let mine: Vec<&String> = f
                .comments
                .iter()
                .map(|(_, b, ..)| b)
                .filter(|b| b.starts_with(&format!("<!-- evald-report:{key} -->\n")))
                .collect();
            assert_eq!(mine.len(), 1, "{key}");
            assert!(mine[0].contains(&format!("{key} re-run 2")), "{}", mine[0]);
            assert!(
                !mine[0].contains(MARKER),
                "the report's own marker is replaced: {}",
                mine[0]
            );
        }
    }
    // A key that could close the HTML comment is refused before any call.
    let out = run(
        "github",
        &report(3),
        vec![
            ("GITHUB_API_URL", api),
            ("GITHUB_REPOSITORY", "acme/agent".into()),
            ("GITHUB_TOKEN", "gh-secret".into()),
            ("EVALD_PR_NUMBER", "42".into()),
            ("EVALD_COMMENT_KEY", "x --> <b>".into()),
        ],
    )
    .await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("EVALD_COMMENT_KEY may hold"));
}
