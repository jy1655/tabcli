use agent_bridge::{
    FirstPartyCli, cli_version_is_supported, confirm_explicit_close, provider_adapter,
    provider_launch_args, provider_model_args, supported_clis, terminal_safe_text,
    validate_terminal_input,
};

#[test]
fn claude_message_guard_control_fails_closed_without_managed_state() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_tabcli"))
        .args(["native-provider-control", "claude", "message-guard"])
        .env_remove("AGENT_BRIDGE_NATIVE_SESSION_DIR")
        .env_remove("AGENT_BRIDGE_NATIVE_STATE_DIR")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();

    assert!(output.status.success());
    let decision: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(decision["hookSpecificOutput"]["permissionDecision"], "deny");
}

#[test]
fn claude_message_receipt_control_records_nothing_without_managed_state() {
    let state = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_tabcli"))
        .args([
            "native-provider-control",
            "claude",
            "message-receipt",
            "claude-turn-safe123",
        ])
        .env_remove("AGENT_BRIDGE_NATIVE_SESSION_DIR")
        .env("AGENT_BRIDGE_NATIVE_STATE_DIR", state.path())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();

    // A PostToolUse hook cannot undo a send; failing leaves the delivery unconfirmed.
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(std::fs::read_dir(state.path()).unwrap().count(), 0);
}

#[test]
fn supported_cli_versions_use_a_minimum_not_an_exact_pin() {
    assert!(cli_version_is_supported(FirstPartyCli::Codex, "codex-cli 0.147.0").unwrap());
    assert!(cli_version_is_supported(FirstPartyCli::Codex, "codex-cli 0.148.3").unwrap());
    assert!(!cli_version_is_supported(FirstPartyCli::Codex, "codex-cli 0.146.9").unwrap());

    assert!(cli_version_is_supported(FirstPartyCli::Claude, "2.1.302 (Claude Code)").unwrap());
    assert!(cli_version_is_supported(FirstPartyCli::Claude, "2.2.0 (Claude Code)").unwrap());
    assert!(!cli_version_is_supported(FirstPartyCli::Claude, "2.1.233 (Claude Code)").unwrap());

    assert!(cli_version_is_supported(FirstPartyCli::Agy, "agy 1.5.17").unwrap());
    assert!(cli_version_is_supported(FirstPartyCli::Agy, "agy 1.6.0").unwrap());
    assert!(!cli_version_is_supported(FirstPartyCli::Agy, "agy 1.5.16").unwrap());
    assert!(!cli_version_is_supported(FirstPartyCli::Agy, "agy 1.5.17-rc.1").unwrap());

    assert!(cli_version_is_supported(FirstPartyCli::Pi, "0.84.1").unwrap());
    assert!(cli_version_is_supported(FirstPartyCli::Pi, "pi 0.85.0").unwrap());
    assert!(!cli_version_is_supported(FirstPartyCli::Pi, "pi 0.84.0").unwrap());
}

#[test]
fn claude_public_version_admission_rejects_older_stable_releases() {
    for version in ["2.1.301", "2.1.234"] {
        assert!(
            !cli_version_is_supported(FirstPartyCli::Claude, &format!("{version} (Claude Code)"))
                .unwrap(),
            "{version}"
        );
    }
}

#[test]
fn claude_public_version_admission_rejects_prereleases() {
    for version in ["2.1.309-beta.1", "2.1.302-beta.1", "3.0.0-rc.1"] {
        assert!(
            !cli_version_is_supported(FirstPartyCli::Claude, &format!("{version} (Claude Code)"))
                .unwrap(),
            "{version}"
        );
    }
}

#[test]
fn claude_public_version_admission_accepts_stable_floor_and_newer() {
    for version in ["2.1.302", "2.1.309", "2.2.0", "3.0.0"] {
        assert!(
            cli_version_is_supported(FirstPartyCli::Claude, &format!("{version} (Claude Code)"))
                .unwrap(),
            "{version}"
        );
    }
}

#[test]
fn other_providers_keep_accepting_prereleases_above_their_minimum() {
    for (provider, version) in [
        (FirstPartyCli::Codex, "codex-cli 0.148.0-beta.1"),
        (FirstPartyCli::Agy, "agy 1.5.18-beta.1"),
        (FirstPartyCli::Pi, "pi 0.85.0-beta.1"),
    ] {
        assert!(
            cli_version_is_supported(provider, version).unwrap(),
            "{version}"
        );
    }
}

#[test]
fn yolo_is_forwarded_only_when_the_new_session_explicitly_requests_it() {
    assert!(provider_launch_args(FirstPartyCli::Codex, false).is_empty());
    assert!(provider_launch_args(FirstPartyCli::Claude, false).is_empty());
    assert!(provider_launch_args(FirstPartyCli::Agy, false).is_empty());
    assert!(provider_launch_args(FirstPartyCli::Pi, false).is_empty());

    assert_eq!(
        provider_launch_args(FirstPartyCli::Codex, true),
        ["--dangerously-bypass-approvals-and-sandbox"]
    );
    assert_eq!(
        provider_launch_args(FirstPartyCli::Claude, true),
        ["--dangerously-skip-permissions"]
    );
    assert_eq!(
        provider_launch_args(FirstPartyCli::Agy, true),
        ["--dangerously-skip-permissions"]
    );
    assert_eq!(provider_launch_args(FirstPartyCli::Pi, true), ["--approve"]);
}

#[test]
fn close_requires_an_explicit_confirmation_flag() {
    assert!(confirm_explicit_close(false).is_err());
    assert!(confirm_explicit_close(true).is_ok());
}

#[test]
fn the_native_bridge_accepts_each_supported_visible_cli() {
    assert_eq!("codex".parse(), Ok(FirstPartyCli::Codex));
    assert_eq!("claude".parse(), Ok(FirstPartyCli::Claude));
    assert_eq!("agy".parse(), Ok(FirstPartyCli::Agy));
    assert_eq!("pi".parse(), Ok(FirstPartyCli::Pi));
    assert!("unknown".parse::<FirstPartyCli>().is_err());
}

#[test]
fn supported_clis_are_backed_by_one_complete_adapter_registry() {
    assert_eq!(
        supported_clis(),
        &[
            FirstPartyCli::Codex,
            FirstPartyCli::Claude,
            FirstPartyCli::Agy,
            FirstPartyCli::Pi,
        ]
    );

    for &cli in supported_clis() {
        let adapter = provider_adapter(cli);
        assert_eq!(adapter.cli(), cli);
        assert_eq!(adapter.command(), cli.as_str());
        assert_eq!(adapter.minimum_version(), cli.minimum_version());
    }
}

#[test]
fn each_provider_adapter_owns_its_native_effort_policy() {
    assert_eq!(
        provider_adapter(FirstPartyCli::Codex)
            .effort_args("xhigh")
            .unwrap(),
        ["-c", "model_reasoning_effort=\"xhigh\""]
    );
    assert_eq!(
        provider_adapter(FirstPartyCli::Claude)
            .effort_args("max")
            .unwrap(),
        ["--effort", "max"]
    );
    assert_eq!(
        provider_adapter(FirstPartyCli::Agy)
            .effort_args("high")
            .unwrap(),
        ["--effort", "high"]
    );
    assert_eq!(
        provider_adapter(FirstPartyCli::Pi)
            .effort_args("minimal")
            .unwrap(),
        ["--thinking", "minimal"]
    );
}

#[test]
fn codex_normalizes_only_pi_qualified_openai_codex_models() {
    assert_eq!(
        provider_model_args(FirstPartyCli::Codex, "openai-codex/gpt-5.6-sol"),
        ["--model", "gpt-5.6-sol"]
    );
    assert_eq!(
        provider_model_args(FirstPartyCli::Codex, "gpt-5.6-sol"),
        ["--model", "gpt-5.6-sol"]
    );
    assert_eq!(
        provider_model_args(FirstPartyCli::Codex, "openai-codex/"),
        ["--model", "openai-codex/"]
    );

    for provider in [FirstPartyCli::Claude, FirstPartyCli::Agy, FirstPartyCli::Pi] {
        assert_eq!(
            provider_model_args(provider, "openai-codex/gpt-5.6-sol"),
            ["--model", "openai-codex/gpt-5.6-sol"]
        );
    }
}

#[test]
fn claude_normalizes_only_the_observed_fable5_model_alias() {
    assert_eq!(
        provider_model_args(FirstPartyCli::Claude, "Fable5"),
        ["--model", "Fable"]
    );
    assert_eq!(
        provider_model_args(FirstPartyCli::Claude, "Fable"),
        ["--model", "Fable"]
    );
    assert_eq!(
        provider_model_args(FirstPartyCli::Claude, "fable5"),
        ["--model", "fable5"]
    );

    for provider in [FirstPartyCli::Codex, FirstPartyCli::Agy, FirstPartyCli::Pi] {
        assert_eq!(
            provider_model_args(provider, "Fable5"),
            ["--model", "Fable5"]
        );
    }
}

#[test]
fn pi_qualifies_only_the_exact_fable_model_alias() {
    assert_eq!(
        provider_model_args(FirstPartyCli::Pi, "Fable"),
        ["--model", "anthropic/claude-fable-5"]
    );
    for model in [
        "fable",
        "Fable5",
        "anthropic/claude-fable-5",
        "provider/model",
    ] {
        assert_eq!(
            provider_model_args(FirstPartyCli::Pi, model),
            ["--model", model]
        );
    }
}

#[test]
fn terminal_input_rejects_submission_and_escape_controls() {
    assert!(validate_terminal_input("line one\nline two\tindented", "prompt").is_ok());
    for control in ['\0', '\r', '\u{1b}', '\u{7f}'] {
        assert!(
            validate_terminal_input(&format!("before{control}after"), "prompt").is_err(),
            "accepted terminal control U+{:04X}",
            u32::from(control)
        );
    }
}

#[test]
fn terminal_output_renders_controls_as_visible_text() {
    let escaped = terminal_safe_text("ok\u{1b}]52;clipboard\u{7}\nnext", true);

    assert_eq!(escaped, "ok\\u{1b}]52;clipboard\\u{7}\nnext");
    assert!(!escaped.contains('\u{1b}'));
    assert!(!escaped.contains('\u{7}'));
}

#[test]
fn release_publication_requires_repository_immutable_releases() {
    let workflow = include_str!("../.github/workflows/release.yml").replace("\r\n", "\n");
    let guard = workflow
        .find("- name: Require immutable releases before publication")
        .expect("release workflow has no immutable-release preflight");
    let publish = workflow
        .find("- name: Publish verified release assets")
        .expect("release workflow has no publication step");
    let guard_step = &workflow[guard..publish];

    assert!(
        guard < publish,
        "immutable-release preflight runs after publish"
    );
    assert!(immutable_release_gate(guard_step));
    for fallback in GITHUB_TOKEN_FALLBACKS {
        assert!(
            !immutable_release_gate(&with_token_fallback(guard_step, fallback)),
            "{fallback}"
        );
    }
}

/// The gate asks the API with the read token and can never fall back to `github.token`.
fn immutable_release_gate(step: &str) -> bool {
    step.contains("repos/${GH_REPO}/immutable-releases")
        && step.contains(".enabled == true")
        && step.contains("GH_TOKEN: ${{ secrets.IMMUTABLE_RELEASES_READ_TOKEN }}")
        && !workflow_identifiers(&step.to_ascii_lowercase()).any(|(name, after)| {
            name == "github_token" || name == "github" && workflow_github_reads_token(after)
        })
}

const GITHUB_TOKEN_FALLBACKS: [&str; 4] = [
    "${{ github.token }}",
    "${{ secrets.GITHUB_TOKEN }}",
    "${{github.token}}",
    "${{ github['token'] }}",
];

/// The gate step with a second binding that holds `github.token` in the given spelling.
fn with_token_fallback(step: &str, spelling: &str) -> String {
    let binding = "GH_TOKEN: ${{ secrets.IMMUTABLE_RELEASES_READ_TOKEN }}\n";
    assert_eq!(step.matches(binding).count(), 1);
    step.replacen(
        binding,
        &format!("{binding}          FALLBACK_TOKEN: {spelling}\n"),
        1,
    )
}

fn release_workflow_job<'a>(workflow: &'a str, job: &str) -> &'a str {
    let jobs = workflow.find("\njobs:\n").expect("workflow has no jobs");
    let start = jobs
        + workflow[jobs..]
            .find(&format!("\n  {job}:\n"))
            .unwrap_or_else(|| panic!("release workflow has no {job} job"))
        + 1;
    let mut end = start;
    for (index, line) in workflow[start..].split_inclusive('\n').enumerate() {
        let text = line.trim_end_matches('\n');
        let job_key = text
            .strip_prefix("  ")
            .and_then(|key| key.strip_suffix(':'));
        if index > 0
            && job_key.is_some_and(|key| {
                !key.is_empty()
                    && key
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
            })
        {
            break;
        }
        end += line.len();
    }
    &workflow[start..end]
}

fn release_uses_validated_checkouts(workflow: &str) -> bool {
    ["test", "build", "integrations", "windows-text", "publish"]
        .iter()
        .all(|job| {
            release_workflow_job(workflow, job)
                .contains("ref: ${{ needs.validate.outputs.commit }}")
        })
}

fn release_builds_wait_for_validation_and_tests(workflow: &str) -> bool {
    release_workflow_job(workflow, "test").contains("\n    needs: validate\n")
        && ["build", "integrations"].iter().all(|job| {
            release_workflow_job(workflow, job).contains("\n    needs: [validate, test]\n")
        })
}

fn release_publish_waits_for_all_artifacts(workflow: &str) -> bool {
    release_workflow_job(workflow, "publish")
        .contains("\n    needs: [validate, build, integrations, windows-text]\n")
}

fn release_integration_rehearsal_is_isolated(workflow: &str) -> bool {
    let rehearsal = release_workflow_job(workflow, "integration-rehearsal");
    rehearsal.contains("\n    if: github.event_name == 'workflow_dispatch'\n")
        && !rehearsal.contains("upload-artifact")
        && !release_workflow_job(workflow, "publish")
            .lines()
            .filter(|line| line.starts_with("    needs:"))
            .any(|line| line.contains("integration-rehearsal"))
}

fn mutate_release_job(workflow: &str, job: &str, old: &str, new: &str) -> String {
    let original = release_workflow_job(workflow, job);
    assert_eq!(
        original.matches(old).count(),
        1,
        "mutation must change exactly one line in {job}"
    );
    workflow.replacen(original, &original.replacen(old, new, 1), 1)
}

#[test]
fn release_validation_checks_the_annotated_tag_on_the_remote() {
    let workflow = include_str!("../.github/workflows/release.yml").replace("\r\n", "\n");
    let validate = release_workflow_job(&workflow, "validate");

    // actions/checkout rewrites the local tag ref to the commit, so only the remote still
    // holds the tag object, and the check must not depend on a second fetch.
    assert!(validate.contains("persist-credentials: false"));
    assert!(validate.contains("git/ref/tags/${RELEASE_TAG}"));
    assert!(validate.contains("git/tags/${ref_sha}"));
    assert!(validate.contains("is not an annotated tag"));
    assert!(!validate.contains("git cat-file"));
    assert!(!validate.contains("git fetch"));
    assert!(
        validate.contains("git merge-base --is-ancestor \"$tag_commit\" refs/remotes/origin/main")
    );
}

#[test]
fn release_jobs_build_and_publish_the_validated_commit() {
    let workflow = include_str!("../.github/workflows/release.yml").replace("\r\n", "\n");

    // A tag name can be moved while the run is in progress; only validation resolves it.
    assert_eq!(
        workflow
            .matches("ref: refs/tags/${{ env.RELEASE_TAG }}")
            .count(),
        1
    );
    assert!(release_uses_validated_checkouts(&workflow));
    for job in ["test", "build", "integrations", "windows-text", "publish"] {
        let mutated = mutate_release_job(
            &workflow,
            job,
            "ref: ${{ needs.validate.outputs.commit }}",
            "ref: ${{ github.sha }}",
        );
        assert!(!release_uses_validated_checkouts(&mutated), "{job}");
    }
    let publish = release_workflow_job(&workflow, "publish");
    assert_eq!(
        publish
            .matches("VALIDATED_TAG_OBJECT: ${{ needs.validate.outputs.tag_object }}")
            .count(),
        2
    );
}

#[test]
fn release_stops_before_building_when_immutable_releases_cannot_be_confirmed() {
    let workflow = include_str!("../.github/workflows/release.yml").replace("\r\n", "\n");
    let validate = release_workflow_job(&workflow, "validate");
    let gate = validate
        .find("- name: Require immutable releases before building")
        .expect("release validation has no early immutable-release gate");
    let gate_step = &validate[gate..];

    assert!(immutable_release_gate(gate_step));
    for fallback in GITHUB_TOKEN_FALLBACKS {
        assert!(
            !immutable_release_gate(&with_token_fallback(gate_step, fallback)),
            "{fallback}"
        );
    }
    assert!(
        release_workflow_job(&workflow, "test").contains("\n    needs: validate\n"),
        "tests must not spend runners before the gate has passed"
    );
    assert!(
        release_workflow_job(&workflow, "build").contains("needs: [validate, test]"),
        "artifacts must not be built before the gate has passed"
    );
}

#[test]
fn release_dependencies_and_integration_rehearsal_reject_job_local_mutations() {
    let workflow = include_str!("../.github/workflows/release.yml").replace("\r\n", "\n");
    assert!(release_builds_wait_for_validation_and_tests(&workflow));
    for (job, needs) in [
        ("test", "    needs: validate\n"),
        ("build", "    needs: [validate, test]\n"),
        ("integrations", "    needs: [validate, test]\n"),
    ] {
        let mutated = mutate_release_job(&workflow, job, needs, "");
        assert!(
            !release_builds_wait_for_validation_and_tests(&mutated),
            "{job}"
        );
    }
    assert!(release_publish_waits_for_all_artifacts(&workflow));
    for needs in [
        "needs: [validate, build, windows-text]",
        "needs: [validate, build, integrations]",
    ] {
        let mutated = mutate_release_job(
            &workflow,
            "publish",
            "needs: [validate, build, integrations, windows-text]",
            needs,
        );
        assert!(!release_publish_waits_for_all_artifacts(&mutated));
    }

    assert!(release_integration_rehearsal_is_isolated(&workflow));
    for (old, new) in [
        ("    if: github.event_name == 'workflow_dispatch'\n", ""),
        (
            "    steps:\n",
            "    steps:\n      - uses: actions/upload-artifact@fixture\n",
        ),
    ] {
        let mutated = mutate_release_job(&workflow, "integration-rehearsal", old, new);
        assert!(!release_integration_rehearsal_is_isolated(&mutated));
    }
    let mutated = mutate_release_job(
        &workflow,
        "publish",
        "needs: [validate, build, integrations, windows-text]",
        "needs: [validate, build, integrations, windows-text, integration-rehearsal]",
    );
    assert!(!release_integration_rehearsal_is_isolated(&mutated));
}

#[test]
fn release_downloads_only_named_release_artifacts() {
    fn scoped_downloads(workflow: &str) -> bool {
        let publish = release_workflow_job(workflow, "publish");
        let downloads = publish
            .split("\n      - ")
            .filter(|step| step.contains("uses: actions/download-artifact@"))
            .collect::<Vec<_>>();
        // The Linux archive is kept apart until the integration verifier has run.
        downloads.len() == 4
            && [
                ("aarch64-apple-darwin", "dist"),
                ("x86_64-pc-windows-msvc", "dist"),
                ("integrations", "dist"),
                ("x86_64-unknown-linux-gnu", "dist-linux"),
            ]
            .iter()
            .all(|(name, path)| {
                downloads
                    .iter()
                    .filter(|step| {
                        step.contains(&format!("\n          name: {name}\n"))
                            && step
                                .lines()
                                .any(|line| line == format!("          path: {path}"))
                            && !step.contains("pattern:")
                            && !step.contains("merge-multiple:")
                            && (*name != "integrations"
                                || step.contains("if: hashFiles('scripts/integrations.py') != ''"))
                    })
                    .count()
                    == 1
            })
    }
    let workflow = include_str!("../.github/workflows/release.yml").replace("\r\n", "\n");
    assert!(scoped_downloads(&workflow));
    for replacement in ["", "          name: '*'\n", "          pattern: '*'\n"] {
        let mutated = mutate_release_job(
            &workflow,
            "publish",
            "          name: aarch64-apple-darwin\n",
            replacement,
        );
        assert!(!scoped_downloads(&mutated));
    }
    let mutated = mutate_release_job(
        &workflow,
        "publish",
        "    steps:\n",
        "    steps:\n      - uses: actions/download-artifact@fixture\n        with:\n          path: dist\n",
    );
    assert!(!scoped_downloads(&mutated));
}

const WINDOWS_TEXT_JOB: &str = "windows-text";
const WINDOWS_TEXT_STEP: &str = "      - name: Verify the Windows archive's text members\n";

/// The step that starts with `marker`, up to the next step of the same job.
fn release_step<'a>(job: &'a str, marker: &str) -> Option<&'a str> {
    let start = job.find(marker)?;
    let end = job[start + 1..]
        .find("\n      - ")
        .map_or(job.len(), |end| start + end + 2);
    Some(&job[start..end])
}

fn release_job_needs(job: &str) -> Vec<&str> {
    job.lines()
        .find_map(|line| line.strip_prefix("    needs: "))
        .map(|needs| {
            needs
                .trim_start_matches('[')
                .trim_end_matches(']')
                .split(", ")
                .collect()
        })
        .unwrap_or_default()
}

// The release-workflow checks below catch an ordinary edit made by mistake, not one written to
// get past them: they read plain text through these helpers rather than parse YAML.
fn workflow_identifier_part(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Each identifier in `text` (a run of letters, digits, `_` and `-`) with the text after it.
fn workflow_identifiers(text: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let start = rest.find(workflow_identifier_part)?;
        let length = rest[start..]
            .find(|c| !workflow_identifier_part(c))
            .unwrap_or(rest.len() - start);
        let (name, after) = (&rest[start..start + length], &rest[start + length..]);
        rest = after;
        Some((name, after))
    })
}

/// Whether `text` may reach a credential or bring in YAML from elsewhere. The scan guards edits
/// made to this repository's workflow, not every form YAML allows: it reads plain text, so a
/// comment, a quote or an expression cannot hide a reference, and it may refuse harmless text. Refused: any identifier `secrets` (GitHub
/// ignores case and accepts `secrets['NAME']`, `secrets . NAME` and `toJSON(secrets)`); any
/// identifier `github` not followed by `.` and a property other than `token`; a YAML alias
/// (`*name`).
fn workflow_text_may_read_credentials(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    // A merge key (`<<`) takes an alias or a mapping written in place, which the scan reads.
    // A shell `case` pattern `*)` and a glob inside a word are not aliases.
    let alias = text.match_indices('*').any(|(index, _)| {
        text[..index].ends_with([' ', '[', ',', '\n'])
            && text[index + 1..].starts_with(|c: char| !c.is_whitespace() && c != ')')
    });
    alias
        || workflow_identifiers(&text).any(|(name, after)| match name {
            "secrets" => true,
            "github" => workflow_github_reads_token(after),
            _ => false,
        })
}

/// The property after a `github` identifier (`github.sha` gives `sha`); None without a `.`, as
/// in an index (`github['sha']`) or the whole object.
fn workflow_github_property(after: &str) -> Option<&str> {
    let property = after.trim_start().strip_prefix('.')?.trim_start();
    let length = property
        .find(|c| !workflow_identifier_part(c))
        .unwrap_or(property.len());
    Some(&property[..length])
}

fn workflow_github_reads_token(after: &str) -> bool {
    workflow_github_property(after).is_none_or(|property| matches!(property, "" | "token"))
}

/// Whether `text` has an `if` key, however it is quoted or spaced, or an explicit key (`? if`),
/// whose `:` is on a line of its own.
fn workflow_text_has_if_key(text: &str) -> bool {
    let explicit = text
        .lines()
        .any(|line| line.trim_start_matches([' ', '-']).starts_with("? "));
    explicit
        || workflow_identifiers(&text.to_ascii_lowercase()).any(|(name, after)| {
            name == "if"
                && after
                    .trim_start_matches(['\'', '"'])
                    .trim_start()
                    .starts_with(':')
        })
}

/// The candidate verifier runs in its own read-only job, which publication waits for.
fn release_checks_windows_text_before_publication(workflow: &str) -> bool {
    if !workflow.contains(&format!("\n  {WINDOWS_TEXT_JOB}:\n")) {
        return false;
    }
    let job = release_workflow_job(workflow, WINDOWS_TEXT_JOB);
    let publish = release_workflow_job(workflow, "publish");
    let verifier = "scripts/verify_windows_archive_text.py";
    let steps = job.split("\n      - ").skip(1).collect::<Vec<_>>();
    let [validated, candidate, download, check] = steps.as_slice() else {
        return false;
    };
    // The text check needs the validated text, the workflow commit's verifier and the
    // Windows archive, in that order, and nothing in this job may skip or excuse a failure.
    let inputs = validated.starts_with("uses: actions/checkout@")
        && validated.contains("\n          ref: ${{ needs.validate.outputs.commit }}\n")
        && validated.contains("\n          persist-credentials: false")
        && !validated.contains("path:")
        && candidate.starts_with("uses: actions/checkout@")
        && candidate.contains("\n          ref: ${{ github.sha }}\n")
        && candidate.contains("\n          path: workflow-source\n")
        && candidate.contains(&format!("\n          sparse-checkout: {verifier}\n"))
        && candidate.contains("\n          sparse-checkout-cone-mode: false\n")
        && candidate.contains("\n          persist-credentials: false")
        && download.starts_with("uses: actions/download-artifact@")
        && download.contains("\n          name: x86_64-pc-windows-msvc\n")
        && download.lines().any(|line| line == "          path: dist")
        && !download.contains("pattern:")
        && !download.contains("merge-multiple:");
    let check_runs = format!("      - {check}").starts_with(WINDOWS_TEXT_STEP)
        && check.contains("\n          RELEASE_COMMIT: ${{ needs.validate.outputs.commit }}\n")
        && workflow_step_script(check, "name: Verify the Windows archive's text members\n")
            .contains(&format!(
                "python3 -I workflow-source/{verifier} \"$RELEASE_COMMIT\" \"$windows\""
            ));
    // The job inherits the workflow-level `env`, so everything above `jobs` is read as well. A
    // comment-only line binds nothing. One indented deeper than a binding stays in the scan:
    // it can be the content of a multi-line value, where `#` is literal.
    let header = workflow
        .split_once("\njobs:\n")
        .map(|(header, _)| {
            header
                .lines()
                .filter(|line| {
                    !["#", " #", "  #"]
                        .iter()
                        .any(|start| line.starts_with(start))
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    // GitHub reads top-level keys in any order; this workflow keeps them above `jobs`.
    let env_in_header = workflow.matches("\nenv:").count() == 1 && header.contains("\nenv:");
    let read_only = env_in_header
        && job.contains("\n    permissions:\n      contents: read\n    steps:\n")
        && !workflow_text_may_read_credentials(job)
        && !workflow_text_may_read_credentials(&header);
    let unconditional = !job.contains("continue-on-error") && !workflow_text_has_if_key(job);
    // Publication runs only after the check succeeded, and never runs the candidate itself.
    let publish_keys = publish
        .lines()
        .filter(|line| line.starts_with("    ") && !line.starts_with("     "))
        .collect::<Vec<_>>()
        .join("\n");
    let publish_text = publish.to_ascii_lowercase();
    let checkouts = workflow_identifiers(&publish_text)
        .filter(|(name, after)| {
            *name == "actions"
                && after
                    .strip_prefix("/checkout")
                    .is_some_and(|rest| !rest.starts_with(workflow_identifier_part))
        })
        .count();
    let candidate = workflow_identifiers(&publish_text).any(|(name, after)| match name {
        "github" => workflow_github_property(after).is_none_or(|property| property == "sha"),
        "github_sha" | "verify_windows_archive_text" => true,
        _ => false,
    });
    let publication_waits = release_job_needs(publish).contains(&WINDOWS_TEXT_JOB)
        && !workflow_text_has_if_key(&publish_keys)
        && !publish_keys.contains("continue-on-error")
        && checkouts == 1
        && !candidate;
    release_job_needs(job) == ["validate", "build"]
        && inputs
        && check_runs
        && read_only
        && unconditional
        && publication_waits
}

#[test]
fn release_checks_the_windows_text_members_before_publication() {
    let workflow = include_str!("../.github/workflows/release.yml").replace("\r\n", "\n");
    assert!(release_checks_windows_text_before_publication(&workflow));

    let job = release_workflow_job(&workflow, WINDOWS_TEXT_JOB);
    let without_job = workflow.replacen(job, "", 1);
    assert!(!release_checks_windows_text_before_publication(
        &without_job
    ));
    assert_eq!(workflow.matches("\nenv:\n").count(), 1);
    let env = workflow.find("\nenv:\n").unwrap() + "\nenv:\n".len();
    // Insert after the workflow-level RELEASE_TAG binding, found by name.
    let after_release_tag = |workflow: &str, text: &str| {
        let binding = workflow.find("\n  RELEASE_TAG: ").unwrap() + 1;
        let end = binding + workflow[binding..].find('\n').unwrap() + 1;
        format!("{}{text}{}", &workflow[..end], &workflow[end..])
    };
    let token_comment = "  # Bind no secret or github.token here.\n";
    // Comments are not bindings, wherever they sit in the block.
    let comment_below_env = format!(
        "{}  # A comment directly below env.\n{}",
        &workflow[..env],
        &workflow[env..]
    );
    let comment_between_bindings = after_release_tag(
        &workflow,
        &format!("{token_comment}  RELEASE_NOTE: fixture\n"),
    );
    let comment_with_one_space =
        after_release_tag(&workflow, " # Bind no secret or github.token here.\n");
    for (harmless, workflow) in [
        ("comment below env", &comment_below_env),
        ("comment indented by one space", &comment_with_one_space),
        ("comment between bindings", &comment_between_bindings),
    ] {
        assert!(
            release_checks_windows_text_before_publication(workflow),
            "{harmless}"
        );
    }
    // A `#` inside a multi-line value is content, so a secret after it is bound.
    for value in [
        "|-\n    # SECRET",
        ">-\n    # SECRET",
        "\"first\n    # SECRET\"",
    ] {
        let value = value.replace("SECRET", "${{ secrets.IMMUTABLE_RELEASES_READ_TOKEN }}");
        let mutated = after_release_tag(&workflow, &format!("  INHERITED_TOKEN: {value}\n"));
        assert!(
            !release_checks_windows_text_before_publication(&mutated),
            "{value}"
        );
    }
    for base in [&workflow, &comment_below_env] {
        for (comment, inherited) in [
            (
                "# A comment in column zero.\n",
                "${{ secrets.IMMUTABLE_RELEASES_READ_TOKEN }}",
            ),
            ("", "${{ github.token }}"),
            (token_comment, "${{ github.token }}"),
        ] {
            let mutated =
                after_release_tag(base, &format!("{comment}  INHERITED_TOKEN: {inherited}\n"));
            assert!(
                !release_checks_windows_text_before_publication(&mutated),
                "workflow-level {inherited}"
            );
        }
    }
    let check = release_step(job, WINDOWS_TEXT_STEP).unwrap();
    let download = release_step(job, "      - uses: actions/download-artifact@").unwrap();
    let without_check = mutate_release_job(&workflow, WINDOWS_TEXT_JOB, check, "");
    assert!(!release_checks_windows_text_before_publication(
        &without_check
    ));
    let check_first = mutate_release_job(
        &without_check,
        WINDOWS_TEXT_JOB,
        download,
        &format!("{check}{download}"),
    );
    assert!(!release_checks_windows_text_before_publication(
        &check_first
    ));

    let runs_on = "    runs-on: ubuntu-latest\n";
    let step_with = |line: &str| format!("{WINDOWS_TEXT_STEP}{line}");
    let commit = "          RELEASE_COMMIT: ${{ needs.validate.outputs.commit }}\n";
    let in_step = |text: &str| {
        mutate_release_job(
            &workflow,
            WINDOWS_TEXT_JOB,
            commit,
            &format!("{commit}{text}"),
        )
    };
    let in_job = |text: &str| {
        mutate_release_job(
            &workflow,
            WINDOWS_TEXT_JOB,
            runs_on,
            &format!("{runs_on}{text}"),
        )
    };
    let in_step_env = |value: &str| in_step(&format!("          INHERITED_VALUE: {value}\n"));
    let inherited =
        |value: &str| after_release_tag(&workflow, &format!("  INHERITED_VALUE: {value}\n"));
    // GitHub reads context names in any case, through an index, with spaces around `.`, and as
    // a whole object.
    for credential in [
        "${{ secrets['IMMUTABLE_RELEASES_READ_TOKEN'] }}",
        "${{ secrets . IMMUTABLE_RELEASES_READ_TOKEN }}",
        "${{ SECRETS.IMMUTABLE_RELEASES_READ_TOKEN }}",
        "${{ toJSON(secrets) }}",
        "${{ format('}}{0}', secrets.IMMUTABLE_RELEASES_READ_TOKEN) }}",
        "${{ github['token'] }}",
        "${{ github . token }}",
        "${{ GitHub.Token }}",
        "${{ toJSON(github) }}",
        "${{ github.* }}",
    ] {
        for (place, mutated) in [
            ("step env", in_step_env(credential)),
            ("workflow env", inherited(credential)),
        ] {
            assert!(
                !release_checks_windows_text_before_publication(&mutated),
                "{place}: {credential}"
            );
        }
    }
    // A comment that opens a quote or an expression hides nothing from the plain-text scan.
    let secret = "${{ secrets.IMMUTABLE_RELEASES_READ_TOKEN }}";
    // The alias cases anchor the environment of the preflight step, which binds the secret.
    let secret_env =
        "        env:\n          GH_TOKEN: ${{ secrets.IMMUTABLE_RELEASES_READ_TOKEN }}\n";
    let anchored = |alias: &str, mutated: String| {
        assert!(mutated.contains(secret_env));
        mutated.replacen(
            secret_env,
            &secret_env.replacen("env:", &format!("env: &{alias}"), 1),
            1,
        )
    };
    let late_env = {
        let start = workflow.find("\nenv:\n").unwrap() + 1;
        let end = workflow.find("\njobs:\n").unwrap() + 1;
        let env = workflow[start..end].trim_end();
        format!(
            "{}{}\n{env}\n  CHECK: {secret}\n",
            &workflow[..start],
            workflow[end..].trim_end()
        )
    };
    for (case, mutated) in [
        (
            "comment in the workflow env",
            after_release_tag(
                &workflow,
                &format!("  NOTE: note # ${{{{ '\n  CHECK: {secret}\n"),
            ),
        ),
        (
            "comment in the step env",
            in_step(&format!(
                "          NOTE: note # ${{{{ '\n          CHECK: {secret}\n"
            )),
        ),
        (
            "comment in a flow mapping",
            in_job(&format!(
                "    env: {{ NOTE: note, # ${{{{ '\n      CHECK: \"{secret}\" }}\n"
            )),
        ),
        ("quoted if key", in_step("        'if': false\n")),
        ("spaced if key", in_step("        \"if\" : false\n")),
        (
            "explicit if key",
            in_step("        ? if # guard\n        : false\n"),
        ),
        (
            "alias in the job",
            anchored("shared", in_job("    env: *shared\n")),
        ),
        (
            "dotted alias in the job",
            anchored(".shared", in_job("    env: *.shared\n")),
        ),
        (
            "alias as a workflow env value",
            after_release_tag(&workflow, "  SOURCE: &shared fixture\n  COPY: *shared\n"),
        ),
        ("workflow env after the jobs", late_env),
    ] {
        assert!(
            !release_checks_windows_text_before_publication(&mutated),
            "{case}"
        );
    }
    for harmless in ["${{ GITHUB.SHA }}", "${{ github . sha }}"] {
        for (place, mutated) in [
            ("step env", in_step_env(harmless)),
            ("workflow env", inherited(harmless)),
        ] {
            assert!(
                release_checks_windows_text_before_publication(&mutated),
                "{place}: {harmless}"
            );
        }
    }
    for (target, old, new) in [
        (WINDOWS_TEXT_JOB, "    needs: [validate, build]\n", "    needs: validate\n".to_owned()),
        (WINDOWS_TEXT_JOB, "      contents: read\n", "      contents: write\n".to_owned()),
        (
            WINDOWS_TEXT_JOB,
            "      contents: read\n",
            "      contents: read\n      actions: write\n".to_owned(),
        ),
        (
            WINDOWS_TEXT_JOB,
            commit,
            format!("{commit}          GH_TOKEN: ${{{{ secrets.IMMUTABLE_RELEASES_READ_TOKEN }}}}\n"),
        ),
        (
            WINDOWS_TEXT_JOB,
            runs_on,
            format!("    if: github.event_name == 'workflow_dispatch'\n{runs_on}"),
        ),
        (WINDOWS_TEXT_JOB, runs_on, format!("    continue-on-error: true\n{runs_on}")),
        (
            WINDOWS_TEXT_JOB,
            WINDOWS_TEXT_STEP,
            step_with("        continue-on-error: true\n"),
        ),
        (
            WINDOWS_TEXT_JOB,
            WINDOWS_TEXT_STEP,
            step_with("        if: github.event_name == 'workflow_dispatch'\n"),
        ),
        (
            WINDOWS_TEXT_JOB,
            commit,
            "          RELEASE_COMMIT: ${{ github.sha }}\n".to_owned(),
        ),
        (WINDOWS_TEXT_JOB, "          path: workflow-source\n", String::new()),
        (WINDOWS_TEXT_JOB, "          sparse-checkout-cone-mode: false\n", String::new()),
        (
            WINDOWS_TEXT_JOB,
            "          name: x86_64-pc-windows-msvc\n",
            "          name: aarch64-apple-darwin\n".to_owned(),
        ),
        (
            "publish",
            "    needs: [validate, build, integrations, windows-text]\n",
            "    needs: [validate, build, integrations]\n".to_owned(),
        ),
        ("publish", runs_on, format!("    if: always()\n{runs_on}")),
        ("publish", runs_on, format!("    'if': always()\n{runs_on}")),
        ("publish", runs_on, format!("    \"if\" : always()\n{runs_on}")),
        ("publish", runs_on, format!("    if : always()\n{runs_on}")),
        ("publish", runs_on, format!("    ? if\n    : always()\n{runs_on}")),
        ("publish", runs_on, format!("    'continue-on-error': true\n{runs_on}")),
        (
            "publish",
            "ref: ${{ needs.validate.outputs.commit }}",
            "ref: ${{ github . sha }}".to_owned(),
        ),
        (
            "publish",
            "ref: ${{ needs.validate.outputs.commit }}",
            "ref: ${{ github['sha'] }}".to_owned(),
        ),
        (
            "publish",
            "    steps:\n",
            "    steps:\n      - run: git checkout \"$GITHUB_SHA\"\n".to_owned(),
        ),
        (
            "publish",
            "    steps:\n",
            "    steps:\n      - uses: 'actions/checkout@fixture'\n".to_owned(),
        ),
        (
            "publish",
            "    steps:\n",
            "    steps:\n      - uses:  actions/checkout@fixture\n".to_owned(),
        ),
        (
            "publish",
            "    steps:\n",
            "    steps:\n      - run: python3 scripts/./verify_windows_archive_text.py\n".to_owned(),
        ),
        (
            "publish",
            "    steps:\n",
            "    steps:\n      - uses: actions/checkout@fixture\n        with:\n          ref: ${{ github.sha }}\n          path: workflow-source\n"
                .to_owned(),
        ),
    ] {
        let mutated = mutate_release_job(&workflow, target, old, &new);
        assert!(
            !release_checks_windows_text_before_publication(&mutated),
            "{target}: {new:?}"
        );
    }
}

/// Whether a rehearsal (`workflow_dispatch`) of `workflow` can reach no release write.
fn release_rehearsal_cannot_publish(workflow: &str) -> bool {
    // Any `gh release` subcommand, however spaced.
    let release_steps = workflow
        .split("\n      - ")
        .filter(|step| {
            workflow_identifiers(step).any(|(name, after)| {
                name == "gh"
                    && after
                        .trim_start_matches(' ')
                        .strip_prefix("release")
                        .is_some_and(|rest| !rest.starts_with(workflow_identifier_part))
            })
        })
        .collect::<Vec<_>>();
    // Only a rehearsal may continue without the immutable-release token: every `exit` without a
    // failure status, `exit 0` or a bare `exit`, sits in the rehearsal branch.
    let tolerated_only_in_rehearsal = workflow_identifiers(workflow)
        .filter(|(name, after)| {
            *name == "exit"
                && !after
                    .trim_start_matches(' ')
                    .starts_with(|c: char| ('1'..='9').contains(&c))
        })
        .all(|(name, after)| {
            let before = &workflow[..workflow.len() - after.len() - name.len()];
            before
                .rfind("if [ \"$GITHUB_EVENT_NAME\" = \"workflow_dispatch\" ]; then")
                .is_some_and(|condition| !before[condition..].contains("\n            fi\n"))
        });
    release_steps.len() == 2
        && release_steps
            .iter()
            .all(|step| step.contains("\n        if: github.event_name == 'push'\n"))
        && tolerated_only_in_rehearsal
}

// Without the attempt check, a rerun of an older pull request commit shares the newest commit's
// group and cancels its required checks; without the event check, runs on main would share one.
#[test]
fn ci_shares_a_cancellation_group_only_between_first_pull_request_runs() {
    let workflow = include_str!("../.github/workflows/ci.yml").replace("\r\n", "\n");
    let concurrency = workflow
        .split_once("\nconcurrency:\n")
        .and_then(|(_, rest)| rest.split_once("\njobs:\n"))
        .map(|(block, _)| block.trim_end());
    assert_eq!(
        concurrency,
        Some(concat!(
            "  group: ci-${{ github.event_name == 'pull_request' && github.run_attempt == '1'",
            " && github.ref || github.run_id }}\n",
            "  cancel-in-progress: true"
        ))
    );
}

#[test]
fn release_rehearsal_never_publishes() {
    let workflow = include_str!("../.github/workflows/release.yml").replace("\r\n", "\n");
    assert!(workflow.contains("\n  workflow_dispatch:\n"));
    assert!(release_rehearsal_cannot_publish(&workflow));

    // A failed token check that ends with a bare `exit` passes with the status of `echo`.
    let failed_check = "is not configured.\"\n            exit 1\n";
    for (job, old, new) in [
        (
            "publish",
            "    steps:\n",
            "    steps:\n      - run: gh  release create \"$RELEASE_TAG\" dist/*\n",
        ),
        (
            "publish",
            "    steps:\n",
            "    steps:\n      - run: gh release upload \"$RELEASE_TAG\" dist/*\n",
        ),
        (
            "publish",
            failed_check,
            "is not configured.\"\n            exit\n",
        ),
        (
            "validate",
            failed_check,
            "is not configured.\"\n            exit\n",
        ),
    ] {
        let mutated = mutate_release_job(&workflow, job, old, new);
        assert!(
            !release_rehearsal_cannot_publish(&mutated),
            "{job}: {new:?}"
        );
    }
}

#[test]
fn release_artifact_job_is_isolated_from_mutable_terminal_app_installs() {
    let workflow = include_str!("../.github/workflows/release.yml").replace("\r\n", "\n");
    let build_job = release_workflow_job(&workflow, "build");

    assert!(
        build_job.contains("needs: [validate, test]"),
        "artifact build must wait for the isolated release test job"
    );
    assert!(
        release_build_skips_mutable_installs(build_job),
        "mutable terminal app installers must not run in the artifact-producing job"
    );
    let build = "      - shell: pwsh\n";
    for install in [
        "brew install iterm2 --cask",
        "brew reinstall --cask iterm2",
        "brew  install --cask iterm2",
    ] {
        let mutated = mutate_release_job(
            &workflow,
            "build",
            build,
            &format!("      - run: {install}\n{build}"),
        );
        assert!(
            !release_build_skips_mutable_installs(release_workflow_job(&mutated, "build")),
            "{install}"
        );
    }
}

fn release_build_skips_mutable_installs(build_job: &str) -> bool {
    !workflow_identifiers(build_job).any(|(name, _)| name == "brew")
}

fn workflow_step_script(workflow: &str, marker: &str) -> String {
    let workflow = workflow.replace("\r\n", "\n");
    let step = &workflow[workflow
        .find(marker)
        .unwrap_or_else(|| panic!("release workflow has no step {marker}"))..];
    let run = "        run: |\n";
    let body = &step[step.find(run).expect("step has no script") + run.len()..];
    let script = body
        .lines()
        .take_while(|line| line.is_empty() || line.starts_with("          "))
        .map(|line| line.strip_prefix("          ").unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !script.contains("${{"),
        "workflow expressions must reach release scripts through env"
    );
    script
}

#[test]
fn workflow_script_extraction_is_identical_for_lf_and_crlf() {
    let workflow = "      - name: Example\n        run: |\n          first\n          second\n      - name: Next\n";
    let marker = "      - name: Example\n";
    let lf = workflow_step_script(workflow, marker);
    let crlf = workflow_step_script(&workflow.replace('\n', "\r\n"), marker);

    assert_eq!(lf, "first\nsecond");
    assert_eq!(crlf, lf);
}

// The release scripts are executed exactly as the workflow holds them, against a throwaway
// repository and stand-ins for `gh` and `sha256sum`.
#[cfg(unix)]
mod release_workflow_behavior {
    use super::workflow_step_script;
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        process::{Command, Output},
    };

    const WORKFLOW: &str = include_str!("../.github/workflows/release.yml");
    const TAG_OBJECT: &str = "1111111111111111111111111111111111111111";
    const VALIDATED_TAG: &str = "tag\t1111111111111111111111111111111111111111";
    const MOVED_TAG: &str = "tag\t2222222222222222222222222222222222222222";
    const LIGHTWEIGHT_TAG: &str = "commit\t1111111111111111111111111111111111111111";

    fn step_script(marker: &str) -> String {
        workflow_step_script(WORKFLOW, marker)
    }

    fn git(repository: &Path, arguments: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(repository)
            .args(arguments)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "release test")
            .env("GIT_AUTHOR_EMAIL", "release@example.invalid")
            .env("GIT_COMMITTER_NAME", "release test")
            .env("GIT_COMMITTER_EMAIL", "release@example.invalid")
            .output()
            .expect("git is required for the release workflow tests");
        assert!(
            output.status.success(),
            "git {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    struct Fixture {
        _root: tempfile::TempDir,
        repository: PathBuf,
        bin: PathBuf,
        log: PathBuf,
        main_commit: String,
        side_commit: String,
    }

    fn fixture() -> Fixture {
        package_fixture("tabcli", true)
    }

    fn package_fixture(package: &str, notices: bool) -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repository");
        let bin = root.path().join("bin");
        fs::create_dir_all(repository.join("docs/releases")).unwrap();
        fs::create_dir(&bin).unwrap();
        fs::write(
            repository.join("Cargo.toml"),
            format!("[package]\nname = \"{package}\"\nversion = \"1.2.3\"\n"),
        )
        .unwrap();
        if notices {
            fs::write(repository.join("THIRD_PARTY_NOTICES.md"), "notices\n").unwrap();
        }
        fs::write(repository.join("LICENSE"), "license\n").unwrap();
        fs::write(repository.join("docs/releases/1.2.3.md"), "notes\n").unwrap();
        git(&repository, &["init", "-q"]);
        git(&repository, &["add", "-A"]);
        git(&repository, &["commit", "-q", "-m", "main"]);
        let main_commit = git(&repository, &["rev-parse", "HEAD"]);
        git(
            &repository,
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        git(&repository, &["checkout", "-q", "--detach"]);
        fs::write(repository.join("outside-main"), "x\n").unwrap();
        git(&repository, &["add", "-A"]);
        git(&repository, &["commit", "-q", "-m", "outside main"]);
        let side_commit = git(&repository, &["rev-parse", "HEAD"]);
        git(&repository, &["checkout", "-q", "--detach", &main_commit]);

        // `gh` answers with what the workflow's --jq expressions would print.
        let gh = r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_GH_LOG"
case "$1 $2" in
  "api "*/git/ref/tags/*) [ -n "$FAKE_REF" ] || exit 1; printf '%s\n' "$FAKE_REF" ;;
  "api "*/git/tags/*) [ -n "$FAKE_TAG" ] || exit 1; printf '%s\n' "$FAKE_TAG" ;;
  "release view") case "$*" in
      *isImmutable*) printf '%s\n' "$FAKE_PUBLISHED" ;;
      *) printf '%s\n' "$FAKE_ASSETS" ;;
    esac ;;
  "release create"|"release edit") ;;
  *) exit 1 ;;
esac
"#;
        let sha256sum = "#!/bin/sh\nif [ \"$1\" = -c ]; then exec shasum -a 256 \"$@\"; fi\nprintf 'feedface  %s\\n' \"$1\"\n";
        for (name, body) in [("gh", gh), ("sha256sum", sha256sum)] {
            fs::write(bin.join(name), body).unwrap();
            fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o700)).unwrap();
        }
        Fixture {
            log: root.path().join("gh.log"),
            _root: root,
            repository,
            bin,
            main_commit,
            side_commit,
        }
    }

    impl Fixture {
        fn run(&self, script: &str, environment: &[(&str, &str)]) -> Output {
            let _ = fs::remove_file(&self.log);
            let mut command = Command::new("bash");
            command
                .arg("-c")
                .arg(script)
                .current_dir(&self.repository)
                .env(
                    "PATH",
                    format!("{}:{}", self.bin.display(), std::env::var("PATH").unwrap()),
                )
                .env("FAKE_GH_LOG", &self.log)
                .env("GH_REPO", "owner/repository")
                .env("RELEASE_TAG", "v1.2.3")
                .env("GITHUB_OUTPUT", self.repository.join("github-output"));
            for (name, value) in environment {
                command.env(name, value);
            }
            command
                .output()
                .expect("bash is required for the release workflow tests")
        }

        fn gh_calls(&self) -> String {
            fs::read_to_string(&self.log).unwrap_or_default()
        }
    }

    fn stdout(output: &Output) -> String {
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[test]
    fn validation_accepts_only_the_checked_out_annotated_tag_in_main() {
        let fixture = fixture();
        let script = step_script("      - id: version\n");
        let main_tag = format!("v1.2.3\tcommit\t{}", fixture.main_commit);
        let side_tag = format!("v1.2.3\tcommit\t{}", fixture.side_commit);
        let output_file = fixture.repository.join("github-output");

        for event in ["push", "workflow_dispatch"] {
            let _ = fs::remove_file(&output_file);
            let accepted = fixture.run(
                &script,
                &[
                    ("FAKE_REF", VALIDATED_TAG),
                    ("FAKE_TAG", &main_tag),
                    ("GITHUB_EVENT_NAME", event),
                    ("GITHUB_SHA", &fixture.main_commit),
                ],
            );
            assert!(accepted.status.success(), "{event}: {}", stdout(&accepted));
            assert_eq!(
                fs::read_to_string(&output_file).unwrap(),
                format!(
                    "version=1.2.3\nnotes=docs/releases/1.2.3.md\npackage=tabcli\ncommit={}\ntag_object={TAG_OBJECT}\n",
                    fixture.main_commit
                )
            );
        }

        let other_name = format!("v1.2.4\tcommit\t{}", fixture.main_commit);
        let tree_target = format!("v1.2.3\ttree\t{}", fixture.main_commit);
        let rejected = [
            (
                "a lightweight tag",
                vec![("FAKE_REF", LIGHTWEIGHT_TAG), ("FAKE_TAG", &main_tag)],
                "is not an annotated tag",
            ),
            (
                "a tag that is not on the remote",
                vec![("FAKE_REF", ""), ("FAKE_TAG", &main_tag)],
                "does not exist on the remote",
            ),
            (
                "a tag object with another name",
                vec![("FAKE_REF", VALIDATED_TAG), ("FAKE_TAG", &other_name)],
                "tag object names",
            ),
            (
                "a tag that does not point at a commit",
                vec![("FAKE_REF", VALIDATED_TAG), ("FAKE_TAG", &tree_target)],
                "points at a tree",
            ),
            (
                "a remote tag on another commit than the checkout",
                vec![("FAKE_REF", VALIDATED_TAG), ("FAKE_TAG", &side_tag)],
                "checked-out commit is not the commit",
            ),
            (
                "a push of another commit",
                vec![
                    ("FAKE_REF", VALIDATED_TAG),
                    ("FAKE_TAG", &main_tag),
                    ("GITHUB_SHA", &fixture.side_commit),
                ],
                "pushed ref is not the commit",
            ),
            (
                "a version other than Cargo's",
                vec![
                    ("FAKE_REF", VALIDATED_TAG),
                    ("FAKE_TAG", &main_tag),
                    ("RELEASE_TAG", "v1.2.4"),
                ],
                "does not match Cargo version",
            ),
            (
                "a malformed tag",
                vec![
                    ("FAKE_REF", VALIDATED_TAG),
                    ("FAKE_TAG", &main_tag),
                    ("RELEASE_TAG", "v1.2.3; echo injected"),
                ],
                "is not vMAJOR.MINOR.PATCH",
            ),
        ];
        for (case, overrides, reason) in rejected {
            let mut environment = vec![
                ("GITHUB_EVENT_NAME", "push"),
                ("GITHUB_SHA", fixture.main_commit.as_str()),
            ];
            environment.extend(overrides);
            let output = fixture.run(&script, &environment);
            assert!(!output.status.success(), "accepted {case}");
            assert!(
                stdout(&output).contains(reason),
                "{case}: {}",
                stdout(&output)
            );
        }

        let accepted_environment = [
            ("FAKE_REF", VALIDATED_TAG),
            ("FAKE_TAG", main_tag.as_str()),
            ("GITHUB_EVENT_NAME", "push"),
            ("GITHUB_SHA", fixture.main_commit.as_str()),
        ];
        let notes = fixture.repository.join("docs/releases/1.2.3.md");
        fs::remove_file(&notes).unwrap();
        let without_notes = fixture.run(&script, &accepted_environment);
        assert!(!without_notes.status.success());
        assert!(stdout(&without_notes).contains("is missing"));
        fs::write(&notes, "notes\n").unwrap();

        // The commit of the tag must be contained in main.
        git(
            &fixture.repository,
            &["checkout", "-q", "--detach", &fixture.side_commit],
        );
        let outside = fixture.run(
            &script,
            &[
                ("FAKE_REF", VALIDATED_TAG),
                ("FAKE_TAG", &side_tag),
                ("GITHUB_EVENT_NAME", "push"),
                ("GITHUB_SHA", &fixture.side_commit),
            ],
        );
        assert!(!outside.status.success());
        assert!(stdout(&outside).contains("is not contained in main"));
    }

    #[test]
    fn validation_derives_both_identities_from_the_validated_manifest() {
        for (package, notices) in [("tabcli", true), ("agent-bridge", false)] {
            let fixture = package_fixture(package, notices);
            let main_tag = format!("v1.2.3\tcommit\t{}", fixture.main_commit);
            for event in ["push", "workflow_dispatch"] {
                let output_file = fixture.repository.join("github-output");
                let _ = fs::remove_file(&output_file);
                let output = fixture.run(
                    &step_script("      - id: version\n"),
                    &[
                        ("FAKE_REF", VALIDATED_TAG),
                        ("FAKE_TAG", &main_tag),
                        ("GITHUB_EVENT_NAME", event),
                        ("GITHUB_SHA", &fixture.main_commit),
                    ],
                );
                assert!(output.status.success(), "{}", stdout(&output));
                assert_eq!(
                    fs::read_to_string(output_file).unwrap(),
                    format!(
                        "version=1.2.3\nnotes=docs/releases/1.2.3.md\npackage={package}\ncommit={}\ntag_object={TAG_OBJECT}\n",
                        fixture.main_commit
                    )
                );
            }
        }
    }

    #[test]
    fn validation_rejects_unknown_packages_and_tabcli_without_notices() {
        for (package, notices, reason) in [
            ("unknown", true, "unsupported Cargo package"),
            ("tabcli", false, "THIRD_PARTY_NOTICES.md is missing"),
        ] {
            let fixture = package_fixture(package, notices);
            let main_tag = format!("v1.2.3\tcommit\t{}", fixture.main_commit);
            let output = fixture.run(
                &step_script("      - id: version\n"),
                &[
                    ("FAKE_REF", VALIDATED_TAG),
                    ("FAKE_TAG", &main_tag),
                    ("GITHUB_EVENT_NAME", "workflow_dispatch"),
                ],
            );
            assert!(!output.status.success());
            assert!(stdout(&output).contains(reason), "{}", stdout(&output));
            assert!(!fixture.repository.join("github-output").exists());
        }
    }

    fn executable(path: &Path, version: &str) {
        fs::write(path, format!("#!/bin/sh\nprintf '%s\n' '{version}'\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn package_unix(
        workflow: &str,
        marker: &str,
        package: &str,
        version_line: &str,
        target: &str,
    ) -> Output {
        let fixture = package_fixture(package, package == "tabcli");
        let release = fixture.repository.join(format!("target/{target}/release"));
        fs::create_dir_all(&release).unwrap();
        executable(&release.join(package), version_line);
        let runner = fixture._root.path().join("runner");
        fixture.run(
            &workflow_step_script(workflow, marker),
            &[
                ("PACKAGE", package),
                ("RELEASE_VERSION", "1.2.3"),
                ("TARGET", target),
                ("ARCHIVE", &format!("{package}-1.2.3-{target}.tar.gz")),
                ("RUNNER_TEMP", runner.to_str().unwrap()),
            ],
        )
    }

    #[test]
    fn unix_packaging_runs_both_release_identities_and_the_ci_candidate() {
        for (workflow, marker, package) in [
            (
                WORKFLOW,
                "      - name: Package macOS or Linux archive and checksum",
                "tabcli",
            ),
            (
                WORKFLOW,
                "      - name: Package macOS or Linux archive and checksum",
                "agent-bridge",
            ),
            (
                include_str!("../.github/workflows/ci.yml"),
                "      - name: Package and verify macOS or Linux candidate",
                "tabcli",
            ),
        ] {
            for target in ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"] {
                let output = package_unix(
                    workflow,
                    marker,
                    package,
                    &format!("{package} 1.2.3"),
                    target,
                );
                assert!(
                    output.status.success(),
                    "{target}\n{}\n{}",
                    stdout(&output),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
        }
    }

    #[test]
    fn unix_packaging_rejects_a_version_line_naming_the_wrong_executable() {
        for (workflow, marker, package, wrong) in [
            (
                WORKFLOW,
                "      - name: Package macOS or Linux archive and checksum",
                "tabcli",
                "agent-bridge",
            ),
            (
                WORKFLOW,
                "      - name: Package macOS or Linux archive and checksum",
                "agent-bridge",
                "tabcli",
            ),
            (
                include_str!("../.github/workflows/ci.yml"),
                "      - name: Package and verify macOS or Linux candidate",
                "tabcli",
                "agent-bridge",
            ),
        ] {
            for target in ["aarch64-apple-darwin", "x86_64-unknown-linux-gnu"] {
                let output =
                    package_unix(workflow, marker, package, &format!("{wrong} 1.2.3"), target);
                assert!(
                    !output.status.success(),
                    "accepted {wrong} as {package} ({target})"
                );
            }
        }
    }

    fn release_assets(
        fixture: &Fixture,
        package: &str,
        changed_platform: &str,
        missing: Option<&str>,
        extra: bool,
    ) {
        let dist = fixture.repository.join("dist");
        // The Linux archive is downloaded apart and joins dist after the verifier.
        let dist_linux = fixture.repository.join("dist-linux");
        for directory in [&dist, &dist_linux] {
            let _ = fs::remove_dir_all(directory);
            fs::create_dir(directory).unwrap();
        }
        let stage = fixture.repository.join("archive-stage");
        fs::create_dir_all(&stage).unwrap();
        for (platform, extension, suffix) in [
            ("aarch64-apple-darwin", "tar.gz", ""),
            ("x86_64-pc-windows-msvc", "zip", ".exe"),
            ("x86_64-unknown-linux-gnu", "tar.gz", ""),
        ] {
            let dist = if platform == "x86_64-unknown-linux-gnu" {
                &dist_linux
            } else {
                &dist
            };
            let binary = format!("{package}{suffix}");
            let mut members = vec![binary.as_str(), "LICENSE"];
            if package == "tabcli" {
                members.push("THIRD_PARTY_NOTICES.md");
            }
            if platform == changed_platform {
                members.retain(|member| Some(*member) != missing);
                if extra {
                    members.push("extra");
                }
            }
            for member in &members {
                fs::write(stage.join(member), member).unwrap();
            }
            let archive = dist.join(format!("{package}-1.2.3-{platform}.{extension}"));
            let mut command = if extension == "zip" {
                let mut command = Command::new("zip");
                command.arg("-q").arg(&archive);
                command
            } else {
                let mut command = Command::new("tar");
                command.arg("-czf").arg(&archive);
                command
            };
            let output = command.current_dir(&stage).args(&members).output().unwrap();
            assert!(output.status.success(), "{output:?}");
            let checksum = Command::new("shasum")
                .args(["-a", "256"])
                .arg(archive.file_name().unwrap())
                .current_dir(dist)
                .output()
                .unwrap();
            assert!(checksum.status.success());
            fs::write(
                dist.join(format!(
                    "{}.sha256",
                    archive.file_name().unwrap().to_str().unwrap()
                )),
                checksum.stdout,
            )
            .unwrap();
        }
    }

    #[test]
    fn downloaded_assets_require_exact_members_for_both_identities_and_platforms() {
        for package in ["tabcli", "agent-bridge"] {
            let fixture = package_fixture(package, package == "tabcli");
            let run = || {
                fixture.run(
                    &step_script("      - name: Verify downloaded release assets"),
                    &[("PACKAGE", package), ("RELEASE_VERSION", "1.2.3")],
                )
            };
            release_assets(&fixture, package, "", None, false);
            let accepted = run();
            assert!(accepted.status.success(), "{accepted:?}");
            for (platform, suffix) in [
                ("aarch64-apple-darwin", ""),
                ("x86_64-pc-windows-msvc", ".exe"),
                ("x86_64-unknown-linux-gnu", ""),
            ] {
                let binary = format!("{package}{suffix}");
                let mut members = vec![binary.as_str(), "LICENSE"];
                if package == "tabcli" {
                    members.push("THIRD_PARTY_NOTICES.md");
                }
                for missing in members {
                    release_assets(&fixture, package, platform, Some(missing), false);
                    assert!(
                        !run().status.success(),
                        "accepted missing {missing} in {platform}"
                    );
                }
                release_assets(&fixture, package, platform, None, true);
                assert!(
                    !run().status.success(),
                    "accepted extra member in {platform}"
                );
            }
            release_assets(&fixture, package, "", None, false);
            fs::write(fixture.repository.join("dist/extra-asset"), "extra").unwrap();
            assert!(!run().status.success(), "accepted a seventh asset");
            release_assets(&fixture, package, "", None, false);
            fs::write(fixture.repository.join("dist-linux/extra-asset"), "extra").unwrap();
            assert!(!run().status.success(), "accepted an extra Linux download");
            release_assets(&fixture, package, "", None, false);
            fs::remove_file(fixture.repository.join(format!(
                "dist-linux/{package}-1.2.3-x86_64-unknown-linux-gnu.tar.gz.sha256"
            )))
            .unwrap();
            assert!(
                !run().status.success(),
                "accepted a Linux archive without its checksum"
            );
        }
    }

    #[test]
    fn windows_text_members_must_be_the_validated_text_with_crlf() {
        let verifier =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/verify_windows_archive_text.py");
        for package in ["tabcli", "agent-bridge"] {
            let fixture = package_fixture(package, package == "tabcli");
            let scripts = fixture.repository.join("workflow-source/scripts");
            fs::create_dir_all(&scripts).unwrap();
            fs::copy(&verifier, scripts.join("verify_windows_archive_text.py")).unwrap();
            // The package fixture commits these texts with LF.
            let mut text = vec![("LICENSE", "license\n")];
            if package == "tabcli" {
                text.push(("THIRD_PARTY_NOTICES.md", "notices\n"));
            }
            let stage = fixture._root.path().join("windows-stage");
            let dist = fixture.repository.join("dist");
            fs::create_dir_all(&stage).unwrap();
            fs::create_dir_all(&dist).unwrap();
            let run = |line_ending: &str| {
                let archive = dist.join(format!("{package}-1.2.3-x86_64-pc-windows-msvc.zip"));
                let _ = fs::remove_file(&archive);
                let executable = format!("{package}.exe");
                fs::write(stage.join(&executable), "MZ").unwrap();
                let mut members = vec![executable];
                for (member, content) in &text {
                    fs::write(stage.join(member), content.replace('\n', line_ending)).unwrap();
                    members.push((*member).to_owned());
                }
                let zip = Command::new("zip")
                    .arg("-q")
                    .arg(&archive)
                    .args(&members)
                    .current_dir(&stage)
                    .output()
                    .unwrap();
                assert!(zip.status.success(), "{zip:?}");
                fixture.run(
                    &step_script(super::WINDOWS_TEXT_STEP),
                    &[
                        ("PACKAGE", package),
                        ("RELEASE_VERSION", "1.2.3"),
                        ("RELEASE_COMMIT", &fixture.main_commit),
                    ],
                )
            };

            let accepted = run("\r\n");
            assert!(accepted.status.success(), "{package}: {accepted:?}");
            assert!(stdout(&accepted).contains("with LF converted to CRLF"));

            let rejected = run("\n");
            assert!(!rejected.status.success(), "{package}: accepted LF text");
            let stderr = String::from_utf8_lossy(&rejected.stderr);
            for (member, _) in &text {
                assert!(
                    stderr.contains(&format!("{member}: differs from")),
                    "{package}: {stderr}"
                );
            }
        }
    }

    #[test]
    fn a_moved_tag_is_never_given_a_release() {
        let fixture = fixture();
        let script = step_script("      - name: Publish verified release assets\n");
        fs::create_dir(fixture.repository.join("dist")).unwrap();
        fs::write(fixture.repository.join("dist/asset.tar.gz"), "asset").unwrap();
        let run = |remote_tag: &str| {
            fixture.run(
                &script,
                &[
                    ("NOTES_FILE", "docs/releases/1.2.3.md"),
                    ("VALIDATED_TAG_OBJECT", TAG_OBJECT),
                    ("FAKE_REF", remote_tag),
                ],
            )
        };

        for changed in [MOVED_TAG, LIGHTWEIGHT_TAG, ""] {
            let output = run(changed);
            assert!(
                !output.status.success(),
                "created a release for {changed:?}"
            );
            assert!(!fixture.gh_calls().contains("release create"));
        }
        assert!(stdout(&run(MOVED_TAG)).contains("changed after validation"));

        let unchanged = run(VALIDATED_TAG);
        assert!(unchanged.status.success(), "{}", stdout(&unchanged));
        assert!(fixture.gh_calls().contains(
            "release create v1.2.3 dist/asset.tar.gz --verify-tag --generate-notes --notes-file docs/releases/1.2.3.md --title v1.2.3 --draft"
        ));
    }

    #[test]
    fn publication_needs_matching_assets_the_validated_tag_and_immutability() {
        let fixture = fixture();
        let script = step_script("      - name: Verify draft assets and publish\n");
        fs::create_dir(fixture.repository.join("dist")).unwrap();
        for asset in ["a.tar.gz", "a.tar.gz.sha256"] {
            fs::write(fixture.repository.join("dist").join(asset), asset).unwrap();
        }
        let assets = "a.tar.gz sha256:feedface\na.tar.gz.sha256 sha256:feedface";
        let run = |assets: &str, remote_tag: &str, published: &str| {
            fixture.run(
                &script,
                &[
                    ("VALIDATED_TAG_OBJECT", TAG_OBJECT),
                    ("FAKE_ASSETS", assets),
                    ("FAKE_REF", remote_tag),
                    ("FAKE_PUBLISHED", published),
                ],
            )
        };

        let tampered = run(
            "a.tar.gz sha256:0badf00d\na.tar.gz.sha256 sha256:feedface",
            VALIDATED_TAG,
            "false\ttrue",
        );
        assert!(!tampered.status.success());
        assert!(stdout(&tampered).contains("draft assets differ"));
        assert!(!fixture.gh_calls().contains("release edit"));

        let moved = run(assets, MOVED_TAG, "false\ttrue");
        assert!(!moved.status.success());
        assert!(stdout(&moved).contains("changed after validation"));
        assert!(!fixture.gh_calls().contains("release edit"));

        let mutable = run(assets, VALIDATED_TAG, "false\tfalse");
        assert!(!mutable.status.success());
        assert!(stdout(&mutable).contains("is not published as immutable"));

        let published = run(assets, VALIDATED_TAG, "false\ttrue");
        assert!(published.status.success(), "{}", stdout(&published));
        let calls = fixture.gh_calls();
        let mut position = 0;
        for call in [
            "release view v1.2.3 --json assets",
            "git/ref/tags/v1.2.3",
            "release edit v1.2.3 --draft=false",
            "isDraft,isImmutable",
            "git/ref/tags/v1.2.3",
        ] {
            position += calls[position..]
                .find(call)
                .unwrap_or_else(|| panic!("{call} is missing or out of order in:\n{calls}"))
                + call.len();
        }
    }
}

#[test]
fn readme_install_section_names_the_cargo_version() {
    for (file_name, heading) in [("README.md", "## Install"), ("README.ko.md", "## 설치")] {
        check_readme_install_section(file_name, heading);
    }
}

fn check_readme_install_section(file_name: &str, heading: &str) {
    let readme =
        std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file_name))
            .unwrap_or_else(|error| panic!("{file_name}: {error}"));
    let mut lines = readme.lines().enumerate();
    assert!(
        lines.any(|(_, line)| line == heading),
        "{file_name}: missing {heading} section"
    );
    let mut archives = 0;
    let mut tags = 0;
    for (line_index, line) in lines.take_while(|(_, line)| !line.starts_with("## ")) {
        // Scan three numeric components at word boundaries, allowing a tag's leading `v`.
        for (start, character) in line.char_indices() {
            if !character.is_ascii_digit() {
                continue;
            }
            let before = &line[..start];
            let is_tag = before.ends_with("--tag v");
            if !is_tag
                && before
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
            {
                continue;
            }
            let tail = &line[start..];
            let mut end = 0;
            for component in 0..3 {
                if component > 0 {
                    if tail.as_bytes().get(end) != Some(&b'.') {
                        break;
                    }
                    end += 1;
                }
                let digits = tail[end..].bytes().take_while(u8::is_ascii_digit).count();
                if digits == 0 {
                    break;
                }
                end += digits;
                if component != 2
                    || tail[end..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_alphanumeric() || c == '_')
                {
                    continue;
                }
                let version = &tail[..end];
                // Only these minimum-toolchain phrases are exempt, not every MSRV occurrence.
                if before.ends_with("Rust ")
                    && version == env!("CARGO_PKG_RUST_VERSION")
                    && (tail[end..].starts_with(" or newer") || tail[end..].starts_with(" 이상"))
                {
                    continue;
                }
                assert_eq!(
                    version,
                    env!("CARGO_PKG_VERSION"),
                    "{file_name}:{}: Install version {version} differs from Cargo",
                    line_index + 1
                );
                archives +=
                    usize::from(before.ends_with("tabcli-") && tail[end..].starts_with('-'));
                tags += usize::from(is_tag);
            }
        }
    }
    assert!(
        archives > 0,
        "{file_name}: {heading} must name a versioned archive"
    );
    assert!(
        tags > 0,
        "{file_name}: {heading} must name a versioned --tag"
    );
}

#[test]
fn public_identity_in_version_and_help() {
    assert_eq!(agent_bridge::PUBLIC_COMMAND, "tabcli");
    let version = env!("CARGO_PKG_VERSION");
    for (flag, expected) in [
        ("--version", format!("tabcli {version}")),
        (
            "--help",
            format!("tabcli {version}: TAB: visible terminal sessions for coding agent CLIs"),
        ),
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_tabcli"))
            .arg(flag)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        let text = String::from_utf8(output.stdout).unwrap();
        assert_eq!(text.lines().next(), Some(expected.as_str()));
        if flag == "--help" {
            assert!(text.contains("Claude stable 2.1.302"));
            assert!(text.contains("tabcli hold <session> [--release] [--json]"));
            assert!(text.contains("tabcli cancel <session> [--json]"));
            assert!(text.contains("tabcli status [--workspace PATH | --all-workspaces]"));
            assert!(text.contains("tabcli wait ADDRESS [ADDRESS ...] [--timeout-secs N] [--json]"));
            assert!(text.contains(
                "tabcli close-session <session> --explicit [--with-started-from] [--timeout-secs N] [--json]"
            ));
            assert!(text.contains("--with-started-from also closes"));
        }
        if flag == "--version" {
            assert_eq!(text, format!("{expected}\n"));
        }
    }
}

#[test]
fn runtime_literals_survive_the_public_rename() {
    // 0.1.x sessions, loaded extensions and hooks still consume these exact literals.
    // Count each pinned assignment/literal across its defining source, including
    // other platforms and every producer/consumer: an unchanged reader must not
    // hide a renamed writer. This is not a snapshot of public branding. Review
    // count changes as protocol changes, not as a fixture to regenerate blindly.
    let contracts: std::collections::BTreeMap<String, std::collections::BTreeMap<String, usize>> =
        serde_json::from_str(include_str!("runtime_contract.json")).unwrap();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for (path, fragments) in contracts {
        let source = std::fs::read_to_string(root.join(&path))
            .unwrap()
            .replace("\r\n", "\n");
        // A test's copy of an old literal must not hide a changed production value.
        // Inline test modules follow production code here; their names vary
        // (tests, search_tests, elapsed_tests, startup_tests).
        let production: String = source
            .split_inclusive('\n')
            .take_while(|line| !(line.starts_with("mod ") && line.trim_end().ends_with('{')))
            .collect();
        for (literal, expected_count) in fragments {
            assert!(expected_count > 0 && !literal.is_empty());
            assert_eq!(
                production.matches(&literal).count(),
                expected_count,
                "{path}: {literal:?}: this is a runtime contract, see issue #76"
            );
        }
    }
}

#[test]
fn no_source_hint_uses_the_old_public_command() {
    fn check(directory: &std::path::Path) {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path.file_name().unwrap() != "fixtures" {
                    check(&path);
                }
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let source = std::fs::read_to_string(&path).unwrap();
                let words = source.split_whitespace().collect::<Vec<_>>().join(" ");
                for command in [
                    "ask",
                    "tell",
                    "hold",
                    "cancel",
                    "result",
                    "wait",
                    "inspect",
                    "doctor",
                    "sessions",
                    "status",
                    "search",
                    "consent",
                    "settings",
                    "self-test",
                    "reopen",
                    "close-session",
                    "prune-sessions",
                    "--version",
                    "--help",
                ] {
                    let old_hint = format!("{} {command}", "agent-bridge");
                    assert!(
                        !words.contains(&old_hint),
                        "old public command in {}: {old_hint}",
                        path.display()
                    );
                }
            }
        }
    }
    check(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
}

// PowerShell packaging runs on the Windows test runners; Unix tests also inspect real ZIPs
// with the publication script, but do not stand in for this native execution.
#[cfg(windows)]
mod windows_release_packaging {
    use super::workflow_step_script;
    use std::{fs, process::Command};

    fn package(
        workflow: &str,
        marker: &str,
        identity: &str,
        printed_identity: &str,
    ) -> std::process::Output {
        let root = tempfile::tempdir().unwrap();
        let target = "x86_64-pc-windows-msvc";
        let release = root.path().join(format!("target/{target}/release"));
        fs::create_dir_all(&release).unwrap();
        let source = root.path().join("fixture.rs");
        fs::write(
            &source,
            format!("fn main() {{ println!(\"{printed_identity} 1.2.3\"); }}"),
        )
        .unwrap();
        let compiled = Command::new("rustc")
            .arg(&source)
            .arg("-o")
            .arg(release.join(format!("{identity}.exe")))
            .output()
            .unwrap();
        assert!(compiled.status.success(), "{compiled:?}");
        fs::write(root.path().join("LICENSE"), "license").unwrap();
        if identity == "tabcli" {
            fs::write(root.path().join("THIRD_PARTY_NOTICES.md"), "notices").unwrap();
        }
        let script = root.path().join("package.ps1");
        fs::write(
            &script,
            format!(
                "$ErrorActionPreference = 'Stop'\n{}",
                workflow_step_script(workflow, marker)
            ),
        )
        .unwrap();
        Command::new("pwsh")
            .args(["-NoProfile", "-NonInteractive", "-File"])
            .arg(script)
            .current_dir(root.path())
            .env("PACKAGE", identity)
            .env("RELEASE_VERSION", "1.2.3")
            .env("TARGET", target)
            .env("ARCHIVE", format!("{identity}-1.2.3-{target}.zip"))
            .env("RUNNER_TEMP", root.path().join("runner"))
            .output()
            .unwrap()
    }

    #[test]
    fn windows_packaging_runs_both_release_identities_and_the_ci_candidate() {
        for (workflow, marker, identity) in [
            (
                include_str!("../.github/workflows/release.yml"),
                "      - name: Package Windows archive and checksum",
                "tabcli",
            ),
            (
                include_str!("../.github/workflows/release.yml"),
                "      - name: Package Windows archive and checksum",
                "agent-bridge",
            ),
            (
                include_str!("../.github/workflows/ci.yml"),
                "      - name: Package and verify Windows candidate",
                "tabcli",
            ),
        ] {
            let output = package(workflow, marker, identity, identity);
            assert!(output.status.success(), "{output:?}");
        }
    }

    #[test]
    fn windows_packaging_and_version_check_reject_the_wrong_executable_name() {
        for (workflow, marker, identity, wrong) in [
            (
                include_str!("../.github/workflows/release.yml"),
                "      - name: Package Windows archive and checksum",
                "tabcli",
                "agent-bridge",
            ),
            (
                include_str!("../.github/workflows/release.yml"),
                "      - name: Package Windows archive and checksum",
                "agent-bridge",
                "tabcli",
            ),
            (
                include_str!("../.github/workflows/ci.yml"),
                "      - name: Package and verify Windows candidate",
                "tabcli",
                "agent-bridge",
            ),
            (
                include_str!("../.github/workflows/release.yml"),
                "      - name: Verify binary version",
                "tabcli",
                "agent-bridge",
            ),
            (
                include_str!("../.github/workflows/release.yml"),
                "      - name: Verify binary version",
                "agent-bridge",
                "tabcli",
            ),
        ] {
            let output = package(workflow, marker, identity, wrong);
            assert!(!output.status.success(), "accepted {wrong} as {identity}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("unexpected binary version"),
                "{output:?}"
            );
        }
    }
}
