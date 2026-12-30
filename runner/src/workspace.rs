//! Prépare le dépôt de travail avant de lancer le CLI Claude Code.
//!
//! Clone le dépôt, bascule sur la branche du ticket (nouvelle ou existante)
//! et laisse le push à l'agent lui-même.
//!
//! Le token GitHub ne doit apparaître ni dans un argument de commande (visible
//! dans la table des process et dans `/proc/<pid>/cmdline` pendant toute la
//! durée du sous-processus), ni dans `.git/config`, ni dans les journaux, ni
//! dans l'environnement d'aucun processus qu'hérite l'agent. Il n'est donc
//! jamais mis dans l'URL du remote, ni dans une variable d'environnement
//! héritée : `git` le demande via `GIT_ASKPASS`, un script qui va lui-même le
//! chercher aupres de l'API (`GET /runs/{id}/github-token`, authentifie par
//! `FERRFLEET_RUN_TOKEN`) a chaque invocation, plutot que de le relayer
//! depuis une variable posee a l'avance. Le token ne transite donc jamais par
//! l'environnement du sous-processus `claude` ni d'aucun processus lance par
//! l'agent : seul le chemin (non secret) du script y figure.
//!
//! Ce canal d'authentification (`GitCredentials`) survit à la préparation :
//! il est rendu à l'appelant, qui le garde vivant pour toute la durée du run
//! et le passe au sous-processus `claude`. Sans lui, l'agent ne peut pas
//! pousser sa branche, alors que c'est précisément ce que son prompt lui
//! demande de faire. Le script est supprimé par son `Drop`, donc à la fin du
//! run comme en cas d'échec de la préparation.

use anyhow::{Context, Result, bail};
use ferrfleet_shared::Checkout;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;
use tracing::info;
use uuid::Uuid;

use crate::config::Env;
use crate::redact::{redact, tail};

const GITHUB_REMOTE: &str = "https://x-access-token@github.com";
const STDERR_MAX_LINES: usize = 20;
const STDERR_MAX_BYTES: usize = 4096;

/// Script temporaire pointé par `GIT_ASKPASS` : a chaque invocation par
/// `git`, il recupere lui-meme un token aupres de l'API
/// (`FERRFLEET_API_URL`/`FERRFLEET_RUN_ID`/`FERRFLEET_RUN_TOKEN`, deja
/// presentes dans l'environnement du pod et donc heritees par ce script) et
/// le restitue a `git` sur sa sortie standard. Situé hors du dépôt
/// (répertoire temporaire du système), permissions restreintes au
/// propriétaire, et supprimé par son `Drop`, donc même quand `prepare`
/// échoue en cours de route.
struct AskpassScript {
    path: PathBuf,
}

impl AskpassScript {
    fn create() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("ferrfleet-askpass-{}.sh", Uuid::new_v4()));
        let script = include_str!("askpass.sh");
        std::fs::write(&path, script).context("ecriture du script GIT_ASKPASS")?;
        let mut perms = std::fs::metadata(&path)
            .context("lecture des permissions du script GIT_ASKPASS")?
            .permissions();
        perms.set_mode(0o700);
        std::fs::set_permissions(&path, perms)
            .context("restriction des permissions du script GIT_ASKPASS")?;
        Ok(Self { path })
    }
}

impl Drop for AskpassScript {
    fn drop(&mut self) {
        // Best effort : un `Drop` ne peut pas remonter d'erreur, et c'est le
        // dernier filet avant que le fichier ne traîne sur le disque.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Le canal d'authentification `git` d'un run : uniquement le script
/// `GIT_ASKPASS`, qui va lui-même chercher un token aupres de l'API a chaque
/// invocation.
///
/// Vit aussi longtemps que le run, et pas seulement le temps de la
/// préparation : `git push` est fait par l'agent, pas par le runner, donc le
/// sous-processus `claude` doit hériter des mêmes variables que les commandes
/// `git` d'ici. Aucun token n'est jamais place dans l'environnement d'aucun
/// processus par ce canal : seul le chemin du script `GIT_ASKPASS` (non
/// secret) y va.
///
/// Portee de la garantie : ceci ferme la fuite passive, un `env` accidentel
/// ou déclenché par une injection de prompt dans le contenu d'un ticket ne
/// recrache plus de token. Ca ne retire rien a l'agent : `FERRFLEET_RUN_TOKEN`
/// reste herite par le sous-processus `claude` (necessaire a d'autres appels
/// API du runner), et un agent deliberement malveillant peut toujours
/// appeler `GET /runs/{id}/github-token` lui-meme avec ce jeton. Cet acces
/// delibere reste borne par le fait que le token mint est deja scope au seul
/// depot du run.
pub struct GitCredentials {
    askpass: AskpassScript,
}

impl GitCredentials {
    fn create() -> Result<Self> {
        Ok(Self {
            askpass: AskpassScript::create()?,
        })
    }

    /// Donne à `cmd` de quoi s'authentifier auprès de GitHub sans jamais
    /// écrire ni token ni argument secret dans son environnement.
    pub fn apply(&self, cmd: &mut Command) {
        cmd.env("GIT_ASKPASS", &self.askpass.path)
            // Empêche tout repli interactif qui contournerait GIT_ASKPASS :
            // sans credentials valides, la commande échoue proprement plutôt
            // que d'attendre une saisie qui ne viendra jamais.
            .env("GIT_TERMINAL_PROMPT", "0");
    }
}

/// Clone `checkout.repo` dans `workdir` et bascule sur la branche demandée.
///
/// Rend le canal d'authentification `git` du run, que l'appelant doit garder
/// vivant : il porte le `GIT_ASKPASS` dont l'agent a besoin pour pousser.
///
/// Toute erreur nomme l'étape en échec, pour que le run s'arrête avant le
/// lancement du CLI plutôt que de laisser l'agent travailler dans un dépôt
/// à moitié prêt.
pub async fn prepare(checkout: &Checkout, workdir: &Path, run: &Env) -> Result<GitCredentials> {
    prepare_from(GITHUB_REMOTE, checkout, workdir, run).await
}

async fn prepare_from(
    remote: &str,
    checkout: &Checkout,
    workdir: &Path,
    run: &Env,
) -> Result<GitCredentials> {
    validate_branch_name(&checkout.branch).context("step 'branch name validation'")?;

    // Créé avant le clone. En cas d'échec de la préparation, il sort de
    // portée ici et son `Drop` supprime le script ; en cas de succès, il est
    // rendu à l'appelant, qui le garde vivant pour la durée du run.
    let credentials = GitCredentials::create().context("step 'git authentication setup'")?;

    clone(remote, checkout, workdir, &credentials, run)
        .await
        .context("step 'clone'")?;

    configure_identity(workdir, run)
        .await
        .context("step 'git identity configuration'")?;

    checkout_branch(checkout, workdir, &credentials, run)
        .await
        .context("step 'checkout of the branch'")?;

    Ok(credentials)
}

async fn clone(
    remote: &str,
    checkout: &Checkout,
    workdir: &Path,
    credentials: &GitCredentials,
    run: &Env,
) -> Result<()> {
    // Aucun token dans l'URL : seul le nom d'utilisateur "x-access-token"
    // (fixe, non secret) y figure. `git` demande le mot de passe via
    // `GIT_ASKPASS`.
    let url = format!("{remote}/{}.git", checkout.repo);

    let mut cmd = Command::new("git");
    cmd.current_dir(workdir)
        // Empêche git de retomber sur un credential.helper héritant de
        // l'environnement (keyring, cache, etc.) qui pourrait persister le
        // token en dehors de ce process.
        .arg("-c")
        .arg("credential.helper=")
        .arg("clone")
        .arg("--depth")
        .arg("50");

    if let Some(base) = &checkout.base_branch {
        cmd.arg("--branch").arg(base);
    }

    cmd.arg(&url).arg(".");
    credentials.apply(&mut cmd);

    info!(repo = %checkout.repo, base_branch = ?checkout.base_branch, "clonage du depot");
    run_git(cmd, "git clone", run).await
}

async fn configure_identity(workdir: &Path, run: &Env) -> Result<()> {
    let mut name_cmd = Command::new("git");
    name_cmd
        .current_dir(workdir)
        .arg("config")
        .arg("user.name")
        .arg("ferrfleet[bot]");
    run_git(name_cmd, "git config user.name", run).await?;

    let mut email_cmd = Command::new("git");
    email_cmd
        .current_dir(workdir)
        .arg("config")
        .arg("user.email")
        .arg("ferrfleet[bot]@users.noreply.github.com");
    run_git(email_cmd, "git config user.email", run).await
}

async fn checkout_branch(
    checkout: &Checkout,
    workdir: &Path,
    credentials: &GitCredentials,
    run: &Env,
) -> Result<()> {
    if checkout.existing {
        info!(branch = %checkout.branch, "reprise de la branche existante");

        let mut track_cmd = Command::new("git");
        track_cmd
            .current_dir(workdir)
            .arg("remote")
            .arg("set-branches")
            .arg("--add")
            .arg("origin")
            .arg(&checkout.branch);
        run_git(track_cmd, "git remote set-branches", run).await?;

        // `--` termine l'analyse des options : un nom de branche commençant
        // par `-` ne peut plus être pris pour un flag de `git fetch`.
        let mut fetch_cmd = Command::new("git");
        fetch_cmd
            .current_dir(workdir)
            .arg("fetch")
            .arg("--depth")
            .arg("50")
            .arg("origin")
            .arg("--")
            .arg(&checkout.branch);
        credentials.apply(&mut fetch_cmd);
        run_git(fetch_cmd, "git fetch of the existing branch", run).await?;

        // Un clone `--depth` ne suit que la branche par défaut : le
        // `set-branches` ci-dessus ajoute la branche au refspec d'origin, donc
        // `refs/remotes/origin/<branche>` existe après le fetch. On le
        // référence en forme pleinement qualifiée plutôt qu'en DWIM
        // `git checkout <branche>` : la chaîne "refs/remotes/..." ne peut
        // jamais commencer par `-`, donc ce point de départ n'est jamais
        // ambigu avec une option, quel que soit le contenu de `branche`.
        // L'argument de `-b` n'a pas ce problème non plus : `git` consomme
        // sans condition le jeton qui suit un flag qui attend une valeur.
        let mut checkout_cmd = Command::new("git");
        checkout_cmd
            .current_dir(workdir)
            .arg("checkout")
            .arg("-b")
            .arg(&checkout.branch)
            .arg("--track")
            .arg(format!("refs/remotes/origin/{}", checkout.branch));
        run_git(checkout_cmd, "git checkout of the existing branch", run).await
    } else {
        info!(branch = %checkout.branch, "creation de la branche de travail");
        let mut cmd = Command::new("git");
        cmd.current_dir(workdir)
            .arg("checkout")
            .arg("-b")
            .arg(&checkout.branch);
        run_git(cmd, "git checkout -b", run).await
    }
}

/// Refuse en amont tout nom de branche qui commencerait par `-` : passé tel
/// quel à `git`, un tel nom serait pris pour une option plutôt que pour un
/// argument positionnel. La branche vient aujourd'hui de `branch_name`
/// (partagé), qui ne produit jamais ce préfixe, et demain de l'API GitHub
/// (tâche suivante, branche d'une PR existante) : cette validation ne doit
/// pas reposer sur la discipline de l'appelant, elle s'applique ici, à la
/// source de toute commande git.
fn validate_branch_name(branch: &str) -> Result<()> {
    if branch.is_empty() {
        bail!("nom de branche vide");
    }
    if branch.starts_with('-') {
        bail!(
            "nom de branche invalide : commence par '-' (confondu avec une option git) : {branch}"
        );
    }
    Ok(())
}

/// Lance une commande git et fait échouer avec un message qui nomme l'étape,
/// le code de sortie, la cause probable et la sortie d'erreur de git. Le
/// token n'apparaît dans aucun argument (`GIT_ASKPASS`), mais la sortie est
/// quand même passée par `redact` avant d'être remontée.
async fn run_git(mut cmd: Command, step: &str, run: &Env) -> Result<()> {
    run.apply_to(&mut cmd);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let output = cmd.output().await.map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => {
            anyhow::anyhow!("could not start {step}: git binary not found")
        }
        _ => anyhow::anyhow!("could not start {step}: {err}"),
    })?;
    if !output.status.success() {
        let stderr = tail(
            &redact(String::from_utf8_lossy(&output.stderr).trim()),
            STDERR_MAX_LINES,
            STDERR_MAX_BYTES,
        );
        bail!(
            "{step} failed with exit code {} ({}): {stderr}",
            output.status.code().unwrap_or(-1),
            classify(&stderr)
        );
    }
    Ok(())
}

/// Range l'échec dans une cause lisible, d'après ce que git a écrit.
fn classify(stderr: &str) -> &'static str {
    let lower = stderr.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| lower.contains(n));
    if has(&["no space left on device", "disk quota exceeded"]) {
        "out of disk space"
    } else if has(&[
        "permission denied",
        "authentication failed",
        "could not read username",
        "could not read password",
        "returned error: 401",
        "returned error: 403",
        "write access to repository not granted",
        "repository not found",
        "operation not permitted",
    ]) {
        "missing permission"
    } else if has(&[
        "remote branch",
        "couldn't find remote ref",
        "pathspec",
        "invalid reference",
        "not a valid object",
    ]) {
        "branch or ref not found"
    } else if has(&[
        "could not resolve host",
        "failed to connect",
        "connection timed out",
        "connection refused",
        "connection reset",
        "ssl routines",
        "ssl certificate",
        "ssl_connect",
        "tls handshake",
        "gnutls",
        "unable to access",
    ]) {
        "network failure"
    } else {
        "unclassified git failure"
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AskpassScript, GitCredentials, checkout_branch, classify, prepare_from, run_git,
        validate_branch_name,
    };
    use crate::config::Env;
    use crate::test_support::fake_token;
    use ferrfleet_shared::Checkout;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use tokio::process::Command;
    use uuid::Uuid;

    fn test_env() -> Env {
        Env {
            api_url: "http://api".to_owned(),
            run_id: "run".to_owned(),
            run_token: "token".to_owned(),
            working_dir: None,
            runner_name: None,
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "init.defaultBranch=main",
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

    struct TempRoot(std::path::PathBuf);

    impl std::ops::Deref for TempRoot {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn an_existing_branch_is_checked_out_from_a_shallow_clone() {
        let root = TempRoot(std::env::temp_dir().join(format!("ws-{}", Uuid::new_v4())));
        let origin = root.join("origin");
        let work = root.join("work");
        std::fs::create_dir_all(&origin).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        git(&origin, &["init", "-q"]);
        git(&origin, &["commit", "-q", "--allow-empty", "-m", "base"]);
        git(&origin, &["checkout", "-q", "-b", "test/fuzzing"]);
        git(&origin, &["commit", "-q", "--allow-empty", "-m", "pr"]);
        let pr_head = git(&origin, &["rev-parse", "HEAD"]);
        git(&origin, &["checkout", "-q", "main"]);
        let url = format!("file://{}", origin.display());
        git(&work, &["clone", "-q", "--depth", "50", &url, "."]);

        let checkout = Checkout {
            repo: "o/r".to_owned(),
            base_branch: None,
            branch: "test/fuzzing".to_owned(),
            existing: true,
        };
        let credentials = GitCredentials::create().unwrap();
        checkout_branch(&checkout, &work, &credentials, &test_env())
            .await
            .expect("checkout of the existing branch");

        assert_eq!(git(&work, &["rev-parse", "HEAD"]), pr_head);
        assert_eq!(
            git(&work, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "test/fuzzing"
        );
    }

    #[tokio::test]
    async fn a_git_failure_carries_what_git_said() {
        let env = Env {
            api_url: "http://api".to_owned(),
            run_id: "run".to_owned(),
            run_token: "token".to_owned(),
            working_dir: None,
            runner_name: None,
        };
        let dir = std::env::temp_dir();
        let mut cmd = Command::new("git");
        cmd.current_dir(&dir).arg("definitely-not-a-git-command");

        let err = run_git(cmd, "git test", &env)
            .await
            .unwrap_err()
            .to_string();

        assert!(
            err.starts_with("git test failed with exit code 1 (unclassified git failure)"),
            "{err}"
        );
        assert!(err.contains("definitely-not-a-git-command"), "{err}");
    }

    #[tokio::test]
    async fn a_missing_git_binary_is_reported_as_such() {
        let cmd = Command::new("/nonexistent/ferrfleet-git");

        let err = run_git(cmd, "git test", &test_env())
            .await
            .unwrap_err()
            .to_string();

        assert_eq!(err, "could not start git test: git binary not found");
    }

    #[tokio::test]
    async fn a_failure_reports_redacted_and_capped_stderr() {
        let sample = crate::test_support::fake_token("ghs", 1);
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(format!(
            "echo 'remote: https://{sample}@github.com/o/r' >&2; \
             for i in $(seq 1 100); do echo \"line $i\" >&2; done; exit 3",
        ));

        let err = run_git(cmd, "git test", &test_env())
            .await
            .unwrap_err()
            .to_string();

        assert!(err.starts_with("git test failed with exit code 3"), "{err}");
        assert!(!err.contains(&sample), "{err}");
        assert!(!err.contains("line 80\n"), "{err}");
        assert!(err.ends_with("line 100"), "{err}");
        assert_eq!(err.matches("line ").count(), 20, "{err}");
    }

    #[test]
    fn classify_names_the_cause() {
        assert_eq!(
            classify("write error: No space left on device"),
            "out of disk space"
        );
        assert_eq!(
            classify("remote: Write access to repository not granted.\nfatal: unable to access"),
            "missing permission"
        );
        assert_eq!(
            classify("fatal: Could not resolve host: github.com"),
            "network failure"
        );
        assert_eq!(
            classify("fatal: Remote branch foo not found in upstream origin"),
            "branch or ref not found"
        );
        assert_eq!(classify("boom"), "unclassified git failure");
        assert_eq!(
            classify("fatal: couldn't find remote ref refs/heads/tls-fix"),
            "branch or ref not found"
        );
        assert_eq!(
            classify("fatal: Remote branch ssl-fix not found in upstream origin"),
            "branch or ref not found"
        );
        assert_eq!(
            classify("fatal: couldn't find remote ref refs/heads/openssl-bump"),
            "branch or ref not found"
        );
        assert_eq!(
            classify("fatal: unable to access: error:0A000126:SSL routines"),
            "network failure"
        );
    }

    #[tokio::test]
    async fn a_failing_clone_reports_the_step_exit_code_and_stderr() {
        let root = TempRoot(std::env::temp_dir().join(format!("ws-{}", Uuid::new_v4())));
        std::fs::create_dir_all(&root.0).unwrap();
        let checkout = Checkout {
            repo: "o/r".to_owned(),
            base_branch: Some("no-such-branch".to_owned()),
            branch: "work".to_owned(),
            existing: false,
        };
        let missing = format!("file://{}/missing", root.display());

        let err = match prepare_from(&missing, &checkout, &root, &test_env()).await {
            Ok(_) => panic!("the clone must fail"),
            Err(err) => format!("{err:#}"),
        };

        assert!(err.contains("step 'clone'"), "{err}");
        assert!(err.contains("git clone failed with exit code"), "{err}");
        assert!(err.contains("fatal"), "{err}");
    }

    #[test]
    fn validate_branch_name_rejects_leading_dash() {
        assert!(validate_branch_name("-force").is_err());
    }

    #[test]
    fn validate_branch_name_rejects_empty() {
        assert!(validate_branch_name("").is_err());
    }

    #[test]
    fn validate_branch_name_accepts_normal_names() {
        assert!(validate_branch_name("ferrfleet/ticket-ft-142").is_ok());
    }

    /// Le canal d'authentification doit survivre a `prepare` : sans lui,
    /// `claude` ne recoit pas `GIT_ASKPASS` et l'agent ne peut pas pousser sa
    /// branche. Aucun token ne doit jamais apparaitre dans l'environnement
    /// pose par `apply` : c'est le script `GIT_ASKPASS` lui-meme qui va le
    /// chercher aupres de l'API a chaque invocation.
    #[test]
    fn credentials_carry_only_the_askpass_path_to_a_command() {
        let credentials = GitCredentials::create().expect("creation du canal");
        let mut cmd = tokio::process::Command::new("true");
        credentials.apply(&mut cmd);
        let env: std::collections::HashMap<_, _> = cmd
            .as_std()
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v?.to_str()?.to_owned())))
            .collect();
        assert_eq!(
            env.get("GIT_TERMINAL_PROMPT").map(String::as_str),
            Some("0")
        );
        assert!(env.contains_key("GIT_ASKPASS"));
        assert!(
            !env.keys().any(|k| k.to_uppercase().contains("TOKEN")),
            "aucune variable d'environnement posee par apply() ne doit porter de token"
        );
    }

    #[test]
    fn askpass_script_is_removed_on_drop() {
        let script = AskpassScript::create().expect("creation du script askpass");
        let path = script.path.clone();
        assert!(path.exists(), "le script doit exister apres creation");
        drop(script);
        assert!(!path.exists(), "le script doit disparaitre apres Drop");
    }

    /// Regression pour l'absence de `pipefail` en `sh` POSIX (revue PR #689) :
    /// un `curl | sed` sous `set -e` retenait le statut de `sed`, qui reussit
    /// trivialement meme sur une entree vide. Ce test place un faux `curl` en
    /// tete de `PATH` qui echoue comme le ferait une API injoignable ou une
    /// reponse non-2xx, et verifie que le script askpass sort en erreur SANS
    /// rien imprimer, plutot que de rendre un statut 0 et un mot de passe
    /// vide a `git`.
    #[test]
    fn askpass_script_fails_closed_when_curl_fails() {
        let script = AskpassScript::create().expect("creation du script askpass");

        let fake_bin_dir =
            std::env::temp_dir().join(format!("ferrfleet-fake-bin-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&fake_bin_dir).expect("creation du repertoire du faux curl");
        let fake_curl = fake_bin_dir.join("curl");
        std::fs::write(&fake_curl, "#!/bin/sh\nexit 22\n").expect("ecriture du faux curl");
        let mut perms = std::fs::metadata(&fake_curl)
            .expect("lecture des permissions du faux curl")
            .permissions();
        perms.set_mode(0o700);
        std::fs::set_permissions(&fake_curl, perms).expect("permissions du faux curl");

        let real_path = std::env::var("PATH").unwrap_or_default();
        let fake_path = format!("{}:{real_path}", fake_bin_dir.display());

        let output = run_askpass(
            std::process::Command::new(&script.path)
                .arg(GITHUB_PROMPT)
                .env("PATH", fake_path)
                .env("FERRFLEET_API_URL", "http://127.0.0.1:1")
                .env("FERRFLEET_RUN_ID", "test-run")
                .env("FERRFLEET_RUN_TOKEN", "t0ken"),
        )
        .expect("lancement du script askpass avec le faux curl");

        let _ = std::fs::remove_dir_all(&fake_bin_dir);

        assert!(
            !output.status.success(),
            "le script doit echouer quand curl echoue, pas rendre un statut 0"
        );
        assert!(
            output.stdout.is_empty(),
            "le script ne doit rien imprimer (donc pas de mot de passe vide) quand curl echoue"
        );
    }

    /// Un script fraichement ecrit peut etre execute alors qu'un `fork` d'un
    /// test parallele detient encore le descripteur d'ecriture : `exec` rend
    /// alors ETXTBSY, transitoire. On retente brievement.
    fn run_askpass(cmd: &mut std::process::Command) -> std::io::Result<std::process::Output> {
        let mut attempts = 0;
        loop {
            match cmd.output() {
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 20 => {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                other => return other,
            }
        }
    }

    const GITHUB_PROMPT: &str = "Password for 'https://x-access-token@github.com': ";

    fn askpass_with_fake_tools(curl: &str) -> (std::process::Output, String) {
        askpass_with_prompt(curl, GITHUB_PROMPT)
    }

    fn askpass_with_prompt(curl: &str, prompt: &str) -> (std::process::Output, String) {
        let script = AskpassScript::create().expect("creation du script askpass");
        let dir = std::env::temp_dir().join(format!("ferrfleet-fake-bin-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("repertoire des faux outils");
        for (name, body) in [("curl", curl), ("sleep", "exit 0")] {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("faux outil");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                .expect("permissions du faux outil");
        }
        let path_var = format!(
            "{}:{}",
            dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let output = run_askpass(
            std::process::Command::new(&script.path)
                .arg(prompt)
                .env("PATH", path_var)
                .env("FERRFLEET_API_URL", "http://127.0.0.1:1")
                .env("FERRFLEET_RUN_ID", "test-run")
                .env("FERRFLEET_RUN_TOKEN", "t0ken"),
        )
        .expect("lancement du script askpass");
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        (output, calls)
    }

    fn scripted_curl(replies: &[(&str, &str, i32)]) -> String {
        let cases = replies
            .iter()
            .enumerate()
            .map(|(index, (body, status, code))| {
                format!(
                    "{}) printf '%s\\n%s' '{body}' '{status}'; exit {code};;\n",
                    index + 1
                )
            })
            .collect::<Vec<_>>()
            .concat();
        format!(
            "dir=$(dirname \"$0\")\necho x >> \"$dir/calls\"\nn=$(wc -l < \"$dir/calls\")\ncase $n in\n{cases}*) exit 22;;\nesac"
        )
    }

    fn token() -> String {
        fake_token("ghs", 5)
    }

    fn token_body() -> String {
        format!(r#"{{"token":"{}"}}"#, token())
    }

    #[test]
    fn askpass_script_retries_a_refused_connection_then_prints_the_token() {
        let body = token_body();
        let curl = scripted_curl(&[("", "000", 7), ("", "000", 7), (body.as_str(), "200", 0)]);
        let (output, calls) = askpass_with_fake_tools(&curl);
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), token());
        assert_eq!(calls.lines().count(), 3);
    }

    #[test]
    fn askpass_script_retries_a_503_then_prints_the_token() {
        let body = token_body();
        let curl = scripted_curl(&[("", "503", 0), (body.as_str(), "200", 0)]);
        let (output, calls) = askpass_with_fake_tools(&curl);
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), token());
        assert_eq!(calls.lines().count(), 2);
    }

    #[test]
    fn askpass_script_does_not_retry_a_502_or_504() {
        for status in ["502", "504"] {
            let body = token_body();
            let curl = scripted_curl(&[("", status, 0), (body.as_str(), "200", 0)]);
            let (output, calls) = askpass_with_fake_tools(&curl);
            assert!(!output.status.success(), "{status}");
            assert_eq!(output.stdout, b"", "{status}");
            assert_eq!(calls.lines().count(), 1, "{status} was retried");
        }
    }

    #[test]
    fn askpass_script_gives_up_on_a_persistent_503() {
        let curl = scripted_curl(&[]).replace("*) exit 22;;", "*) printf '\\n503'; exit 0;;");
        let (output, calls) = askpass_with_fake_tools(&curl);
        assert!(!output.status.success());
        assert_eq!(output.stdout, b"");
        assert_eq!(calls.lines().count(), 5);
    }

    #[test]
    fn askpass_script_answers_github_prompts() {
        for prompt in [
            "Password for 'https://x-access-token@github.com': ",
            "Username for 'https://github.com': ",
            "Password for 'https://github.com/owner/repo': ",
        ] {
            let body = token_body();
            let curl = scripted_curl(&[(body.as_str(), "200", 0)]);
            let (output, _) = askpass_with_prompt(&curl, prompt);
            assert!(output.status.success(), "{prompt}");
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), token());
        }
    }

    #[test]
    fn askpass_script_refuses_foreign_hosts_without_calling_the_api() {
        for prompt in [
            "Password for 'https://x-access-token@evil.example': ",
            "Password for 'https://github.com.evil.example': ",
            "Password for 'https://evil.example/github.com': ",
            "Password for 'http://github.com': ",
            "",
        ] {
            let body = token_body();
            let curl = scripted_curl(&[(body.as_str(), "200", 0)]);
            let (output, calls) = askpass_with_prompt(&curl, prompt);
            assert!(!output.status.success(), "{prompt}");
            assert_eq!(output.stdout, b"", "{prompt}");
            assert_eq!(calls, "", "{prompt} reached the API");
        }
    }
}
