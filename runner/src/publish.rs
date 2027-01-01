use std::path::Path;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ferrfleet_shared::Checkout;
use serde_json::{Value, json};
use tokio::process::Command;

use crate::github;
use crate::redact::{redact, tail};

#[cfg(test)]
mod tests;

const CREATE_COMMIT: &str = "mutation($input: CreateCommitOnBranchInput!) \
    { createCommitOnBranch(input: $input) { commit { oid } } }";
const REGULAR_FILE: &str = "100644";
const EXECUTABLE_FILE: &str = "100755";
const NO_FILE: &str = "000000";

pub struct Publication<'a> {
    pub dir: &'a Path,
    pub remote: &'a str,
    pub graphql_url: &'a str,
    pub token: &'a str,
    pub checkout: &'a Checkout,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Published {
    pub commits: usize,
    pub head: String,
}

struct Commit {
    message: String,
    additions: Vec<Value>,
    deletions: Vec<Value>,
}

#[must_use]
pub fn github_remote(repo: &str) -> String {
    format!("https://x-access-token@github.com/{repo}.git")
}

pub async fn publish(publication: &Publication<'_>) -> Result<Published> {
    let Publication {
        dir,
        remote,
        checkout,
        ..
    } = *publication;
    let branch = checkout.branch.as_str();

    let remote_head = remote_head(dir, remote, branch).await?;
    match &remote_head {
        Some(head) => ensure_descends_from(dir, head, branch).await?,
        None if checkout.existing => {
            bail!("branch {branch} no longer exists on GitHub; nothing was pushed")
        }
        None => {}
    }
    let shas = own_commits(dir, remote_head.as_deref()).await?;
    let Some(first) = shas.first() else {
        let head = remote_head.context("there is no commit to push")?;
        return Ok(Published { commits: 0, head });
    };

    let mut commits = Vec::with_capacity(shas.len());
    for sha in &shas {
        commits.push(read_commit(dir, sha).await?);
    }

    let mut head = text(dir, &["rev-parse", "--verify", &format!("{first}^")]).await?;
    if remote_head.as_deref() != Some(head.as_str()) {
        let refspec = format!("{head}:refs/heads/{branch}");
        git(dir, &["push", "--quiet", remote, &refspec])
            .await
            .with_context(|| {
                format!("moving branch {branch} to the commit your work starts from")
            })?;
    }

    for (done, commit) in commits.iter().enumerate() {
        head = create_commit(publication, &head, commit)
            .await
            .with_context(|| format!("{done} of {} commits were pushed", commits.len()))?;
    }

    adopt(dir, remote, branch, &head).await.with_context(|| {
        format!(
            "all {} commits were pushed as {head}, but the local clone was not updated",
            commits.len()
        )
    })?;
    Ok(Published {
        commits: commits.len(),
        head,
    })
}

fn moved(branch: &str) -> String {
    format!(
        "branch {branch} moved on GitHub: run `git fetch origin {branch}`, \
         `git rebase FETCH_HEAD`, then `ferrfleet-runner push` again"
    )
}

async fn remote_head(dir: &Path, remote: &str, branch: &str) -> Result<Option<String>> {
    let wanted = format!("refs/heads/{branch}");
    let listed = text(dir, &["ls-remote", remote, &wanted]).await?;
    Ok(listed
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .find(|(_, name)| *name == wanted)
        .map(|(sha, _)| sha.to_owned()))
}

async fn ensure_descends_from(dir: &Path, head: &str, branch: &str) -> Result<()> {
    if git(dir, &["merge-base", "--is-ancestor", head, "HEAD"])
        .await
        .is_ok()
    {
        return Ok(());
    }
    let seen = lines(&text(dir, &["log", "--walk-reflogs", "--format=%H", "HEAD"]).await?);
    if seen.iter().any(|sha| sha == head) {
        bail!(
            "local history no longer contains the head of {branch} (rebase, amend or reset): \
             pushed commits cannot be rewritten. Run `git reset --keep {head}`, \
             commit only your own changes, then push again"
        );
    }
    bail!(moved(branch));
}

async fn own_commits(dir: &Path, remote_head: Option<&str>) -> Result<Vec<String>> {
    let excluded = remote_head.map(|head| format!("^{head}"));
    let mut args = vec!["rev-list", "--reverse", "HEAD"];
    args.extend(excluded.as_deref());
    args.extend(["--not", "--remotes"]);
    Ok(lines(&text(dir, &args).await?))
}

async fn read_commit(dir: &Path, sha: &str) -> Result<Commit> {
    let parents = text(dir, &["rev-list", "--parents", "--max-count=1", sha]).await?;
    if parents.split_whitespace().count() != 2 {
        bail!("commit {sha} is a merge or has no parent; GitHub cannot sign it through this path");
    }
    let message = text(dir, &["log", "--max-count=1", "--format=%B", sha]).await?;
    let diff = git(
        dir,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--no-commit-id",
            sha,
        ],
    )
    .await?;

    let mut commit = Commit {
        message,
        additions: Vec::new(),
        deletions: Vec::new(),
    };
    let mut fields = diff.split(|byte| *byte == 0);
    while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
        let meta = std::str::from_utf8(meta).context("reading git diff-tree")?;
        let path = std::str::from_utf8(path)
            .with_context(|| format!("commit {sha} has a path that is not UTF-8"))?;
        let mut parts = meta.trim_start_matches(':').split(' ');
        let (Some(old_mode), Some(new_mode), Some(_), Some(blob)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            bail!("unexpected git diff-tree line: {meta}");
        };
        match (old_mode, new_mode) {
            (REGULAR_FILE | EXECUTABLE_FILE, NO_FILE) => {
                commit.deletions.push(json!({ "path": path }));
            }
            (NO_FILE | REGULAR_FILE, REGULAR_FILE) | (EXECUTABLE_FILE, EXECUTABLE_FILE) => {
                let contents = git(dir, &["cat-file", "blob", blob]).await?;
                commit.additions.push(json!({
                    "path": path,
                    "contents": STANDARD.encode(contents),
                }));
            }
            _ => bail!(
                "commit {sha} changes {path} from mode {old_mode} to {new_mode}; \
                 GitHub cannot express symlinks, submodules or mode changes in a signed commit"
            ),
        }
    }
    Ok(commit)
}

async fn create_commit(
    publication: &Publication<'_>,
    expected_head: &str,
    commit: &Commit,
) -> Result<String> {
    let branch = publication.checkout.branch.as_str();
    let (headline, body) = commit
        .message
        .split_once('\n')
        .unwrap_or((&commit.message, ""));
    let input = json!({
        "branch": {
            "repositoryNameWithOwner": publication.checkout.repo,
            "branchName": branch,
        },
        "expectedHeadOid": expected_head,
        "message": { "headline": headline, "body": body.trim() },
        "fileChanges": { "additions": commit.additions, "deletions": commit.deletions },
    });
    let payload = github::graphql(
        publication.graphql_url,
        publication.token,
        CREATE_COMMIT,
        json!({ "input": input }),
    )
    .await?;

    if let Some(errors) = payload.get("errors").and_then(Value::as_array) {
        if errors.iter().any(|error| error["type"] == "STALE_DATA") {
            bail!(moved(branch));
        }
        bail!(
            "GitHub refused the commit: {}",
            redact(&Value::from(errors.clone()).to_string())
        );
    }
    payload["data"]["createCommitOnBranch"]["commit"]["oid"]
        .as_str()
        .map(str::to_owned)
        .context("GitHub returned no commit id")
}

async fn adopt(dir: &Path, remote: &str, branch: &str, head: &str) -> Result<()> {
    let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    git(dir, &["fetch", "--quiet", remote, &refspec]).await?;
    let published = text(dir, &["rev-parse", &format!("{head}^{{tree}}")]).await?;
    let local = text(dir, &["rev-parse", "HEAD^{tree}"]).await?;
    if published != local {
        bail!("pushed as {head}, but its content differs from the local HEAD; inspect both");
    }
    git(dir, &["reset", "--quiet", "--soft", head]).await?;
    Ok(())
}

fn lines(output: &str) -> Vec<String> {
    output.lines().map(str::to_owned).collect()
}

async fn text(dir: &Path, args: &[&str]) -> Result<String> {
    let output = git(dir, args).await?;
    Ok(String::from_utf8(output)
        .context("git printed something that is not UTF-8")?
        .trim()
        .to_owned())
}

async fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["-c", "credential.helper="])
        .args(args)
        .output()
        .await
        .context("could not start git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args[0],
            tail(
                &redact(String::from_utf8_lossy(&output.stderr).trim()),
                20,
                4096
            )
        );
    }
    Ok(output.stdout)
}
