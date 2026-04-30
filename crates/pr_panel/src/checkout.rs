use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use gpui::{AppContext as _, AsyncApp, Entity};
use project::git_store::Repository;
use smol::process::Command;

/// Fetch a pull request as a local branch, then check it out.
///
/// Runs `git fetch <remote> pull/<number>/head:<branch>` directly via the
/// system `git` binary against the repository's working directory, then asks
/// the existing `Repository::change_branch` plumbing to switch to it.
///
/// This bypasses the trait-level fetch plumbing (askpass, etc.) — fine for
/// public PRs that don't require credentials. A future phase can promote this
/// to a proper `GitRepository::fetch_refspec` extension.
pub async fn checkout_pull_request(
    repo: Entity<Repository>,
    work_directory: Arc<Path>,
    pr_number: u32,
    remote: &str,
    cx: &mut AsyncApp,
) -> Result<String> {
    let branch_name = format!("pr-{pr_number}");
    let refspec = format!("pull/{pr_number}/head:{branch_name}");
    let remote = remote.to_string();
    let refspec_for_fetch = refspec.clone();
    let work_dir_for_fetch = work_directory.clone();

    cx.background_spawn(async move {
        let output = Command::new("git")
            .arg("-C")
            .arg(work_dir_for_fetch.as_ref())
            .args(["fetch", &remote, &refspec_for_fetch])
            .output()
            .await
            .with_context(|| {
                format!(
                    "running `git fetch {remote} {refspec_for_fetch}` in {}",
                    work_dir_for_fetch.display()
                )
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("git fetch failed: {stderr}");
        }
        anyhow::Ok(())
    })
    .await?;

    let receiver = repo.update(cx, |repo, _cx| repo.change_branch(branch_name.clone()));
    receiver
        .await
        .context("waiting for branch switch")?
        .with_context(|| format!("switching to branch {branch_name}"))?;

    Ok(branch_name)
}
