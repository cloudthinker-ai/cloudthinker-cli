use serde::Serialize;

use crate::commands::cyber_git::guardrails::BlobPutResult;
use crate::commands::cyber_git::integrator::{IntegrateOutput, NoveltyResult, RestoreResult};
use crate::commands::cyber_git::{ClustersView, JoinResult};
use crate::commands::cyber_pentest::PentestDryRunOutput;

use super::{emit_json, terminal_lines, terminal_text as t, write_line};

fn emit_lines<T: Serialize>(
    value: &T,
    json: bool,
    lines: impl FnOnce(&T) -> Vec<String>,
) -> Result<(), String> {
    if json {
        return emit_json(value);
    }
    let mut out = std::io::stdout().lock();
    lines(value)
        .iter()
        .try_for_each(|line| write_line(&mut out, line))
}

pub fn emit_cyber_git_join(result: &JoinResult, json: bool) -> Result<(), String> {
    emit_lines(result, json, |r| {
        vec![
            format!("worker   {}", t(&r.worker)),
            format!("branch   {}", t(&r.branch)),
            format!("worktree {}", t(&r.worktree)),
            format!("root     {}", t(&r.root)),
        ]
    })
}

pub fn emit_cyber_git_blob(result: &BlobPutResult, json: bool) -> Result<(), String> {
    emit_lines(result, json, |r| {
        vec![
            format!("sha256     {}", t(&r.sha256)),
            format!("bytes      {}", r.bytes),
            format!("media_type {}", t(&r.media_type)),
            format!("blob_path  {}", t(&r.blob_path)),
        ]
    })
}

pub fn emit_cyber_git_integrate(result: &IntegrateOutput, json: bool) -> Result<(), String> {
    emit_lines(result, json, |r| match r {
        IntegrateOutput::Single(one) => {
            let mut lines = vec![format!("status  {}", t(&one.status))];
            lines.extend(one.main.iter().map(|main| format!("main    {}", t(main))));
            if !one.conflicts.is_empty() {
                lines.push(format!("conflicts {}", t(&one.conflicts.join(", "))));
            }
            lines
        }
        IntegrateOutput::Sweep(sweep) => vec![
            format!("status     {}", t(&sweep.status)),
            format!("integrated {}", sweep.integrated_count),
            format!("main       {}", t(&sweep.main)),
        ],
    })
}

pub fn emit_cyber_git_restore(result: &RestoreResult, json: bool) -> Result<(), String> {
    emit_lines(result, json, |r| {
        vec![
            format!("status   {}", t(&r.status)),
            format!("main     {}", t(&r.main)),
            format!(
                "clusters {} ({} confirmed)",
                r.cluster_count, r.confirmed_count
            ),
        ]
    })
}

pub fn emit_cyber_git_board(root: &str, board: &str, json: bool) -> Result<(), String> {
    #[derive(Serialize)]
    struct BoardEnvelope<'a> {
        root: &'a str,
        board: &'a str,
    }
    emit_lines(&BoardEnvelope { root, board }, json, |b| {
        vec![terminal_lines(b.board).trim_end().to_string()]
    })
}

pub fn emit_cyber_git_novelty(result: &NoveltyResult, json: bool) -> Result<(), String> {
    emit_lines(result, json, |r| {
        let mut lines = vec![
            format!("novel        {}", r.novel),
            format!("reason       {}", t(&r.reason)),
            format!("cluster_key  {}", t(&r.cluster_key)),
            format!("auth_context {}", t(&r.auth_context)),
        ];
        lines.extend(
            r.hint
                .iter()
                .map(|hint| format!("hint         {}", t(hint))),
        );
        lines
    })
}

pub fn emit_cyber_git_clusters(view: &ClustersView, json: bool) -> Result<(), String> {
    emit_lines(view, json, |v| {
        let c = &v.clusters;
        let short_main: String = c.main.chars().take(12).collect();
        let mut lines = vec![format!(
            "main {} · surface {} · clusters {} ({} confirmed)",
            t(&short_main),
            c.surface_count,
            c.cluster_count,
            c.confirmed_count
        )];
        lines.extend(v.momentum.iter().map(|m| {
            format!(
                "momentum quiet {}/{} · paused {}",
                m.global_quiet_streak, m.quiet_streak_limit, m.diminishing_returns_paused
            )
        }));
        lines.extend(c.clusters.iter().map(|cl| {
            format!(
                "  [{:<8}] {:<9} {} ({}) — {} (peers: {})",
                t(&cl.severity.to_ascii_uppercase()),
                t(&cl.status),
                t(&cl.endpoint),
                t(&cl.vuln_class),
                t(&cl.title),
                cl.contributors.len()
            )
        }));
        lines
    })
}

pub fn emit_cyber_pentest_dry_run(dry: &PentestDryRunOutput, json: bool) -> Result<(), String> {
    emit_lines(dry, json, |d| {
        let ctx = &d.context;
        let mut lines = vec![
            format!("run_id    {}", t(&ctx.run_id)),
            format!("target    {}", t(&ctx.target)),
            format!("mode      {}", t(ctx.mode.as_str())),
            format!("git_root  {}", t(&ctx.git_root)),
            format!("worktree  {}", t(&ctx.worktree)),
            format!("context   {}", t(&d.context_file)),
        ];
        if !ctx.teammates.is_empty() {
            lines.push("teammates".to_string());
            for tm in &ctx.teammates {
                lines.push(format!("  {} -> {}", t(&tm.worker), t(&tm.worktree)));
            }
        }
        lines.extend([
            String::new(),
            "env".to_string(),
            "  CYBER_GIT_ENABLED=1".to_string(),
            format!("  CYBER_GIT_ROOT={}", t(&ctx.git_root)),
            format!("  CYBER_GIT_WORKTREE={}", t(&ctx.worktree)),
            format!("  CYBER_GIT_WORKER={}", t(&ctx.worker)),
        ]);
        lines
    })
}
