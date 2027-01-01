use std::path::{Path, PathBuf};
use std::process::Command;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ferrfleet_shared::Checkout;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Publication, Published, publish};
use crate::fake_api::{FakeApi, Reply};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args([
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

struct Repos {
    root: PathBuf,
    origin: PathBuf,
    work: PathBuf,
}

impl Drop for Repos {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Repos {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("publish-{}", Uuid::new_v4()));
        let seed = root.join("seed");
        let origin = root.join("origin.git");
        let work = root.join("work");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q"]);
        std::fs::write(seed.join("kept.txt"), "kept\n").unwrap();
        std::fs::write(seed.join("gone.txt"), "gone\n").unwrap();
        commit_all(&seed, "base");
        git(&seed, &["branch", "pr"]);
        git(
            &root,
            &["clone", "-q", "--bare", "seed", origin.to_str().unwrap()],
        );
        let url = format!("file://{}", origin.display());
        git(&root, &["clone", "-q", "--depth", "50", &url, "work"]);
        git(&work, &["config", "user.name", "t"]);
        git(&work, &["config", "user.email", "t@t"]);
        git(&work, &["config", "commit.gpgsign", "false"]);
        Self { root, origin, work }
    }

    fn on_pr_branch() -> Self {
        let repos = Self::new();
        let url = repos.url();
        git(
            &repos.work,
            &["fetch", "-q", &url, "+refs/heads/pr:refs/remotes/origin/pr"],
        );
        git(
            &repos.work,
            &["checkout", "-q", "-b", "pr", "refs/remotes/origin/pr"],
        );
        repos
    }

    fn url(&self) -> String {
        format!("file://{}", self.origin.display())
    }

    fn write(&self, path: &str, contents: &str) {
        std::fs::write(self.work.join(path), contents).unwrap();
    }

    fn origin_head(&self, branch: &str) -> String {
        git(&self.origin, &["rev-parse", branch])
    }

    async fn fake_github(&self) -> FakeApi {
        let origin = self.origin.clone();
        let root = self.root.clone();
        FakeApi::routed(move |request, _| create_commit(&root, &origin, &request.body)).await
    }

    async fn publish(
        &self,
        api: &FakeApi,
        branch: &str,
        existing: bool,
    ) -> anyhow::Result<Published> {
        let checkout = Checkout {
            repo: "o/r".to_owned(),
            base_branch: None,
            branch: branch.to_owned(),
            existing,
        };
        publish(&Publication {
            dir: &self.work,
            remote: &self.url(),
            graphql_url: &api.url,
            token: "user-token",
            checkout: &checkout,
        })
        .await
    }
}

fn create_commit(root: &Path, origin: &Path, body: &str) -> Reply {
    let body: Value = serde_json::from_str(body).unwrap();
    let input = &body["variables"]["input"];
    let branch = input["branch"]["branchName"].as_str().unwrap();
    if git(origin, &["rev-parse", branch]) != input["expectedHeadOid"].as_str().unwrap() {
        return Reply::json(200, &json!({ "errors": [{ "type": "STALE_DATA" }] }));
    }
    let clone = root.join(format!("github-{}", Uuid::new_v4()));
    git(
        root,
        &[
            "clone",
            "-q",
            "--branch",
            branch,
            origin.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    for addition in input["fileChanges"]["additions"].as_array().unwrap() {
        let path = clone.join(addition["path"].as_str().unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let contents = STANDARD
            .decode(addition["contents"].as_str().unwrap())
            .unwrap();
        std::fs::write(path, contents).unwrap();
    }
    for deletion in input["fileChanges"]["deletions"].as_array().unwrap() {
        std::fs::remove_file(clone.join(deletion["path"].as_str().unwrap())).unwrap();
    }
    let headline = input["message"]["headline"].as_str().unwrap();
    git(&clone, &["add", "-A"]);
    git(
        &clone,
        &["commit", "-q", "--author=gh <gh@gh>", "-m", headline],
    );
    git(&clone, &["push", "-q", "origin", branch]);
    let oid = git(&clone, &["rev-parse", "HEAD"]);
    Reply::json(
        200,
        &json!({ "data": { "createCommitOnBranch": { "commit": { "oid": oid } } } }),
    )
}

fn inputs(api: &FakeApi) -> Vec<Value> {
    api.received()
        .iter()
        .map(|r| serde_json::from_str::<Value>(&r.body).unwrap()["variables"]["input"].clone())
        .collect()
}

#[tokio::test]
async fn local_commits_are_recreated_in_order_and_adopted() {
    let repos = Repos::on_pr_branch();
    let base = repos.origin_head("pr");
    repos.write("added file.rs", "fn a() {}\n");
    std::fs::remove_file(repos.work.join("gone.txt")).unwrap();
    commit_all(&repos.work, "test(verify): add harnesses\n\nBody line.");
    repos.write("kept.txt", "changed\n");
    commit_all(&repos.work, "test(verify): add property tests");
    repos.write("untracked.log", "left alone\n");
    let api = repos.fake_github().await;

    let published = repos.publish(&api, "pr", true).await.unwrap();

    assert_eq!(published.commits, 2);
    assert_eq!(published.head, repos.origin_head("pr"));
    assert_eq!(git(&repos.work, &["rev-parse", "HEAD"]), published.head);
    assert_eq!(
        git(&repos.work, &["rev-parse", "refs/remotes/origin/pr"]),
        published.head
    );
    assert_eq!(
        git(&repos.work, &["status", "--porcelain"]),
        "?? untracked.log"
    );
    let sent = inputs(&api);
    assert_eq!(sent[0]["branch"]["repositoryNameWithOwner"], "o/r");
    assert_eq!(sent[0]["expectedHeadOid"], base.as_str());
    assert_eq!(
        sent[0]["message"],
        json!({ "headline": "test(verify): add harnesses", "body": "Body line." })
    );
    assert_eq!(
        sent[0]["fileChanges"],
        json!({
            "additions": [{ "path": "added file.rs", "contents": STANDARD.encode("fn a() {}\n") }],
            "deletions": [{ "path": "gone.txt" }],
        })
    );
    assert_ne!(sent[1]["expectedHeadOid"], base.as_str());
    assert_eq!(
        api.received()[0].authorization.as_deref(),
        Some("Bearer user-token")
    );
}

#[tokio::test]
async fn a_moved_branch_is_refused_then_pushed_after_a_rebase() {
    let repos = Repos::on_pr_branch();
    repos.write("mine.txt", "mine\n");
    commit_all(&repos.work, "mine");
    let other = repos.root.join("other");
    git(
        &repos.root,
        &["clone", "-q", "--branch", "pr", &repos.url(), "other"],
    );
    std::fs::write(other.join("theirs.txt"), "theirs\n").unwrap();
    commit_all(&other, "theirs");
    git(&other, &["push", "-q", "origin", "pr"]);
    let theirs = repos.origin_head("pr");
    let api = repos.fake_github().await;

    let err = repos.publish(&api, "pr", true).await.unwrap_err();

    assert!(
        format!("{err:#}").contains("git rebase FETCH_HEAD"),
        "{err:#}"
    );
    assert_eq!(repos.origin_head("pr"), theirs);
    assert!(api.received().is_empty());

    git(&repos.work, &["fetch", "-q", "origin", "pr"]);
    git(&repos.work, &["rebase", "-q", "FETCH_HEAD"]);
    repos.publish(&api, "pr", true).await.unwrap();

    assert_eq!(git(&repos.origin, &["show", "pr:theirs.txt"]), "theirs");
    assert_eq!(git(&repos.origin, &["show", "pr:mine.txt"]), "mine");
}

#[tokio::test]
async fn a_stale_head_reported_by_github_says_how_to_retry() {
    let repos = Repos::on_pr_branch();
    repos.write("mine.txt", "mine\n");
    commit_all(&repos.work, "mine");
    let before = git(&repos.work, &["rev-parse", "HEAD"]);
    let api =
        FakeApi::start(|_| Reply::json(200, &json!({ "errors": [{ "type": "STALE_DATA" }] })))
            .await;

    let err = repos.publish(&api, "pr", true).await.unwrap_err();

    let shown = format!("{err:#}");
    assert!(shown.contains("0 of 1 commits were pushed"), "{shown}");
    assert!(shown.contains("branch pr moved"), "{shown}");
    assert_eq!(git(&repos.work, &["rev-parse", "HEAD"]), before);
}

#[tokio::test]
async fn a_new_branch_is_created_at_the_base_before_committing() {
    let repos = Repos::new();
    let base = repos.origin_head("main");
    git(
        &repos.work,
        &["checkout", "-q", "-b", "ferrfleet/ticket-ft-1"],
    );
    repos.write("new.txt", "new\n");
    commit_all(&repos.work, "feat: new");
    let api = repos.fake_github().await;

    repos
        .publish(&api, "ferrfleet/ticket-ft-1", false)
        .await
        .unwrap();

    assert_eq!(inputs(&api)[0]["expectedHeadOid"], base.as_str());
    assert_eq!(
        git(&repos.origin, &["show", "ferrfleet/ticket-ft-1:new.txt"]),
        "new"
    );
    assert_eq!(repos.origin_head("main"), base);
}

#[tokio::test]
async fn a_deleted_pull_request_branch_is_not_recreated() {
    let repos = Repos::on_pr_branch();
    repos.write("mine.txt", "mine\n");
    commit_all(&repos.work, "mine");
    git(&repos.origin, &["branch", "-q", "-D", "pr"]);
    let api = repos.fake_github().await;

    let err = repos.publish(&api, "pr", true).await.unwrap_err();

    assert!(err.to_string().contains("no longer exists"), "{err}");
    assert_eq!(git(&repos.origin, &["branch", "--list", "pr"]), "");
}

#[tokio::test]
async fn nothing_new_pushes_nothing() {
    let repos = Repos::on_pr_branch();
    let api = repos.fake_github().await;

    let published = repos.publish(&api, "pr", true).await.unwrap();

    assert_eq!(published.commits, 0);
    assert!(api.received().is_empty());
}

#[tokio::test]
async fn a_merge_commit_is_refused_before_anything_is_sent() {
    let repos = Repos::on_pr_branch();
    git(&repos.work, &["checkout", "-q", "-b", "side"]);
    repos.write("side.txt", "side\n");
    commit_all(&repos.work, "side");
    git(&repos.work, &["checkout", "-q", "pr"]);
    git(
        &repos.work,
        &["merge", "-q", "--no-ff", "-m", "merge", "side"],
    );
    let api = repos.fake_github().await;

    let err = repos.publish(&api, "pr", true).await.unwrap_err();

    assert!(err.to_string().contains("is a merge"), "{err}");
    assert!(api.received().is_empty());
}

#[tokio::test]
async fn a_mode_change_is_refused_before_anything_is_sent() {
    let repos = Repos::on_pr_branch();
    repos.write("fine.txt", "fine\n");
    commit_all(&repos.work, "fine");
    git(&repos.work, &["update-index", "--chmod=+x", "kept.txt"]);
    git(&repos.work, &["commit", "-q", "-m", "chmod"]);
    let api = repos.fake_github().await;

    let err = repos.publish(&api, "pr", true).await.unwrap_err();

    assert!(
        err.to_string()
            .contains("kept.txt from mode 100644 to 100755"),
        "{err}"
    );
    assert!(api.received().is_empty());
}

fn advance_main(repos: &Repos) {
    let other = repos.root.join(format!("main-{}", Uuid::new_v4()));
    git(
        &repos.root,
        &["clone", "-q", &repos.url(), other.to_str().unwrap()],
    );
    std::fs::write(other.join("from-main.txt"), "main\n").unwrap();
    commit_all(&other, "from main");
    git(&other, &["push", "-q", "origin", "main"]);
    git(&repos.work, &["fetch", "-q", "origin", "main"]);
}

#[tokio::test]
async fn a_rebase_of_pushed_commits_is_not_mistaken_for_a_moved_branch() {
    let repos = Repos::on_pr_branch();
    repos.write("first.txt", "first\n");
    commit_all(&repos.work, "first");
    let api = repos.fake_github().await;
    repos.publish(&api, "pr", true).await.unwrap();
    let head = repos.origin_head("pr");
    advance_main(&repos);
    git(&repos.work, &["rebase", "-q", "origin/main"]);

    let err = repos.publish(&api, "pr", true).await.unwrap_err();

    let shown = err.to_string();
    assert!(
        shown.contains(&format!("git reset --keep {head}")),
        "{shown}"
    );
    assert!(!shown.contains("FETCH_HEAD"), "{shown}");
    assert_eq!(repos.origin_head("pr"), head);
}

#[tokio::test]
async fn commits_of_the_base_branch_are_not_recreated() {
    let repos = Repos::on_pr_branch();
    advance_main(&repos);
    let main = repos.origin_head("main");
    git(&repos.work, &["rebase", "-q", "origin/main"]);
    repos.write("mine.txt", "mine\n");
    commit_all(&repos.work, "mine");
    let api = repos.fake_github().await;

    let published = repos.publish(&api, "pr", true).await.unwrap();

    assert_eq!(published.commits, 1);
    assert_eq!(inputs(&api)[0]["expectedHeadOid"], main.as_str());
    assert_eq!(git(&repos.origin, &["rev-parse", "pr~1"]), main);
}

#[tokio::test]
async fn a_push_that_failed_halfway_is_resumed_without_duplicates() {
    let repos = Repos::on_pr_branch();
    repos.write("one.txt", "one\n");
    commit_all(&repos.work, "one");
    repos.write("two.txt", "two\n");
    commit_all(&repos.work, "two");
    let (root, origin) = (repos.root.clone(), repos.origin.clone());
    let api = FakeApi::routed(move |request, n| {
        if n == 1 {
            Reply::json(200, &json!({ "errors": [{ "message": "boom" }] }))
        } else {
            create_commit(&root, &origin, &request.body)
        }
    })
    .await;

    let err = repos.publish(&api, "pr", true).await.unwrap_err();
    assert!(format!("{err:#}").contains("1 of 2 commits"), "{err:#}");

    let err = repos.publish(&api, "pr", true).await.unwrap_err();
    assert!(err.to_string().contains("FETCH_HEAD"), "{err}");

    git(&repos.work, &["fetch", "-q", "origin", "pr"]);
    git(&repos.work, &["rebase", "-q", "FETCH_HEAD"]);
    repos.publish(&api, "pr", true).await.unwrap();

    assert_eq!(
        git(&repos.origin, &["log", "--format=%s", "main..pr"]),
        "two\none"
    );
}

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next()).unwrap() % n
    }

    fn bytes(&mut self) -> Vec<u8> {
        let len = self.below(40);
        (0..len)
            .map(|_| u8::try_from(self.next() & 0xff).unwrap())
            .collect()
    }
}

const SWEEP_PATHS: [&str; 6] = [
    "a.txt",
    "with space.md",
    "dir/nested/é ü.bin",
    "dir/x",
    "tab\there",
    "exec.sh",
];

fn sweep_repos() -> Repos {
    let repos = Repos::on_pr_branch();
    repos.write("exec.sh", "#!/bin/sh\n");
    std::fs::set_permissions(
        repos.work.join("exec.sh"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    git(&repos.work, &["add", "exec.sh"]);
    git(&repos.work, &["commit", "-q", "-m", "exec"]);
    git(&repos.work, &["push", "-q", "origin", "pr"]);
    repos
}

fn random_change(repos: &Repos, rng: &mut Lcg) {
    let path = SWEEP_PATHS[rng.below(SWEEP_PATHS.len())];
    let full = repos.work.join(path);
    if full.exists() && path != "exec.sh" && rng.below(3) == 0 {
        std::fs::remove_file(&full).unwrap();
    } else {
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        let mut contents = rng.bytes();
        contents.push(b'.');
        std::fs::write(&full, contents).unwrap();
    }
}

#[tokio::test]
async fn sweep_published_tree_and_history_match_the_local_commits() {
    for seed in 0..24_u64 {
        let mut rng = Lcg(seed);
        let repos = sweep_repos();
        let commits = 1 + rng.below(3);
        let mut headlines = Vec::new();
        for n in 0..commits {
            for _ in 0..=rng.below(4) {
                random_change(&repos, &mut rng);
            }
            repos.write("count.txt", &format!("{seed}-{n}\n"));
            git(&repos.work, &["add", "-A"]);
            let headline = format!("change {seed}-{n}");
            git(
                &repos.work,
                &["commit", "-q", "-m", &format!("{headline}\n\nbody {n}\n")],
            );
            headlines.push(headline);
        }
        let local_tree = git(&repos.work, &["rev-parse", "HEAD^{tree}"]);
        let api = repos.fake_github().await;

        let published = repos.publish(&api, "pr", true).await.unwrap();

        assert_eq!(published.commits, commits, "seed {seed}");
        assert_eq!(published.head, repos.origin_head("pr"), "seed {seed}");
        assert_eq!(
            git(&repos.origin, &["rev-parse", "pr^{tree}"]),
            local_tree,
            "seed {seed}"
        );
        assert_eq!(
            git(&repos.origin, &["ls-tree", "pr", "exec.sh"])
                .split(' ')
                .next(),
            Some("100755"),
            "seed {seed}"
        );
        headlines.reverse();
        let count = format!("-{commits}");
        assert_eq!(
            git(&repos.origin, &["log", "--format=%s", &count, "pr"]),
            headlines.join("\n"),
            "seed {seed}"
        );
        let sent = inputs(&api);
        for (n, input) in sent.iter().enumerate() {
            assert_eq!(input["message"]["body"], format!("body {n}"), "seed {seed}");
        }
        assert_eq!(
            git(&repos.work, &["status", "--porcelain"]),
            "",
            "seed {seed}"
        );
    }
}

#[tokio::test]
async fn sweep_any_mode_change_is_refused_before_anything_is_sent() {
    let modes: [(&str, &str); 3] = [("exec.sh", "-x"), ("a.txt", "+x"), ("kept.txt", "+x")];
    for seed in 0..12_u64 {
        let mut rng = Lcg(seed);
        let repos = sweep_repos();
        let before = repos.origin_head("pr");
        let commits = 1 + rng.below(3);
        let bad = rng.below(commits);
        for n in 0..commits {
            random_change(&repos, &mut rng);
            git(&repos.work, &["add", "-A"]);
            if n == bad {
                let (path, flag) = modes[rng.below(modes.len())];
                if !repos.work.join(path).exists() {
                    repos.write(path, "x\n");
                    git(&repos.work, &["add", path]);
                }
                git(
                    &repos.work,
                    &["update-index", &format!("--chmod={flag}"), path],
                );
            }
            git(
                &repos.work,
                &["commit", "-q", "--allow-empty", "-m", &format!("c{n}")],
            );
        }
        let api = repos.fake_github().await;

        let err = repos.publish(&api, "pr", true).await.unwrap_err();

        assert!(err.to_string().contains("mode"), "seed {seed}: {err}");
        assert!(api.received().is_empty(), "seed {seed}");
        assert_eq!(repos.origin_head("pr"), before, "seed {seed}");
    }
}
