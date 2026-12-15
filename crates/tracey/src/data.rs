//! Dashboard data building.
//!
//! This module contains the core data structures and functions for building
//! the `DashboardData` that powers the tracey dashboard, MCP, and LSP.

#![allow(dead_code)]

use eyre::Result;
use owo_colors::OwoColorize;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use std::time::{SystemTime, UNIX_EPOCH};
use tracey_core::code_units::CodeUnit;
use tracey_core::{
    ParseWarning, RefVerb, ReqDefinition, ReqReference, Reqs, RuleId, RuleIdMatch,
    classify_reference_for_rule, parse_rule_id,
};
use tracey_core::{CONTAINER_FILE_NAMES, ProjectPath, SUPPORTED_EXTENSIONS, is_supported_file};
use tracey_core::{
    SlugAllocator, SpecFormat, is_spec_extension, parse_spec_with_flow_steps, parse_weight,
    req_anchor_id,
};
use tracing::info;

// Markdown rendering
use marq::InlineCodeHandler;

use crate::config::{Config, FormatConfig};
use crate::rule_suggestions::suggest_similar_rule_ids;
use crate::search;

// ============================================================================
// JSON API Types
// ============================================================================

// Re-export API types from tracey-api crate
pub use tracey_api::{
    ApiCodeRef, ApiCodeUnit, ApiConfig, ApiFileData, ApiFileEntry, ApiForwardData, ApiReverseData,
    ApiRule, ApiSpecData, ApiSpecForward, ApiSpecInfo, ApiStaleRef, OutlineCoverage, OutlineEntry,
    SpecSection, ValidationError, ValidationErrorCode, ValidationResult, ValidationSeverity,
};
use tracey_proto::{LspDiagnostic, LspFileDiagnostics};

// ============================================================================
// Core Types
// ============================================================================

/// Key for implementation-specific data: (spec_name, impl_name)
pub type ImplKey = (String, String);

/// Computed dashboard data that gets rebuilt on file changes
pub struct DashboardData {
    pub config: ApiConfig,
    /// Forward data per implementation: (spec_name, impl_name) -> data
    pub forward_by_impl: BTreeMap<ImplKey, ApiSpecForward>,
    /// Reverse data per implementation: (spec_name, impl_name) -> data
    pub reverse_by_impl: BTreeMap<ImplKey, ApiReverseData>,
    /// Code units per implementation for file API
    pub code_units_by_impl: BTreeMap<ImplKey, BTreeMap<PathBuf, Vec<CodeUnit>>>,
    /// Spec content per implementation (coverage info varies by impl)
    pub specs_content_by_impl: BTreeMap<ImplKey, ApiSpecData>,
    /// Spec include patterns by spec name
    pub spec_includes_by_name: BTreeMap<String, Vec<String>>,
    /// Per-format render options by spec name. Converted into
    /// [`tracey_core::SpecConfigs`] on demand via [`build_spec_configs`].
    pub format_config_by_spec: BTreeMap<String, FormatConfig>,
    /// Source files for full-text index construction
    pub search_files: BTreeMap<PathBuf, Arc<str>>,
    /// Parsed requirement references and warnings by source file, captured during rebuild.
    /// Includes all prefixes found in scanned files (not filtered to a spec prefix).
    pub source_reqs_by_file: BTreeMap<PathBuf, Reqs>,
    /// Rules for full-text index construction
    pub search_rules: Vec<search::RuleEntry>,
    diagnostic_inputs: DiagnosticInputs,
    diagnostics: std::sync::OnceLock<Diagnostics>,
    /// Version number (incremented only when content actually changes)
    pub version: u64,
    /// Delta from previous build (what changed)
    pub delta: crate::server::Delta,
    /// Files matched by test_include patterns (only verify allowed)
    /// r[impl config.impl.test_include]
    pub test_files: std::collections::HashSet<PathBuf>,
}

mod disk_cache;

struct DiagnosticInputs {
    abs_root: PathBuf,
    config_path: PathBuf,
    spec_diagnostics: BTreeMap<PathBuf, Arc<SpecDiagnosticSource>>,
    source_files_by_impl: BTreeMap<ImplKey, BTreeSet<PathBuf>>,
    include_parse_failures: BTreeMap<PathBuf, String>,
    include_parse_failures_by_impl: BTreeMap<ImplKey, BTreeMap<PathBuf, String>>,
}

struct Diagnostics {
    validation_by_impl: BTreeMap<ImplKey, ValidationResult>,
    workspace_diagnostics: Vec<LspFileDiagnostics>,
}

impl DashboardData {
    fn diagnostics(&self) -> &Diagnostics {
        self.diagnostics.get_or_init(|| {
            let inputs = &self.diagnostic_inputs;
            let source_ctx = build_source_diagnostic_context(&self.config, &self.forward_by_impl);
            let source_issues: BTreeMap<PathBuf, Vec<SourceDiagnosticIssue>> = self
                .source_reqs_by_file
                .iter()
                .filter_map(|(path, reqs)| {
                    let content = self.search_files.get(path)?;
                    let issues = collect_source_diagnostic_issues(
                        content,
                        reqs,
                        self.test_files.contains(path),
                        &source_ctx,
                    );
                    Some((path.clone(), issues))
                })
                .collect();
            Diagnostics {
                validation_by_impl: compute_validation_by_impl(
                    &inputs.abs_root,
                    &inputs.config_path,
                    &self.forward_by_impl,
                    &inputs.source_files_by_impl,
                    &self.source_reqs_by_file,
                    &source_issues,
                    &inputs.include_parse_failures_by_impl,
                ),
                workspace_diagnostics: compute_workspace_diagnostics(
                    &inputs.abs_root,
                    &inputs.config_path,
                    &self.config,
                    &self.forward_by_impl,
                    &self.source_reqs_by_file,
                    &inputs.spec_diagnostics,
                    &source_issues,
                    &inputs.include_parse_failures,
                ),
            }
        })
    }

    /// Validation diagnostics by (spec, impl), computed on first use.
    pub fn validation_by_impl(&self) -> &BTreeMap<ImplKey, ValidationResult> {
        &self.diagnostics().validation_by_impl
    }

    /// Workspace diagnostics for LSP publishing, computed on first use.
    pub fn workspace_diagnostics(&self) -> &[LspFileDiagnostics] {
        &self.diagnostics().workspace_diagnostics
    }
}

#[derive(Default)]
pub struct BuildCache {
    source_files: HashMap<PathBuf, Arc<CachedSourceFile>>,
    impl_scan_paths: HashMap<ImplScanKey, CachedScanPaths>,
    spec_scan_paths: HashMap<SpecScanKey, CachedScanPaths>,
    spec_files: HashMap<PathBuf, CachedSpecFile>,
    on_disk: Option<OnDisk>,
}

struct OnDisk {
    root: PathBuf,
    unclaimed: HashMap<PathBuf, disk_cache::ParsedSource>,
    unclaimed_specs: HashMap<PathBuf, disk_cache::ParsedSpec>,
    stale: bool,
    specs_stale: bool,
}

impl BuildCache {
    pub fn on_disk(project_root: &Path) -> Self {
        let unclaimed = disk_cache::load(project_root);
        let unclaimed_specs = disk_cache::load_specs(project_root);
        Self {
            on_disk: Some(OnDisk {
                root: project_root.to_path_buf(),
                stale: unclaimed.is_empty(),
                specs_stale: unclaimed_specs.is_empty(),
                unclaimed,
                unclaimed_specs,
            }),
            ..Self::default()
        }
    }

    pub fn persist(&mut self) {
        let Some(on_disk) = &mut self.on_disk else {
            return;
        };
        if on_disk.stale || !on_disk.unclaimed.is_empty() {
            if let Err(error) = disk_cache::save(&on_disk.root, &self.source_files) {
                tracing::debug!("could not write the parse cache: {error}");
            }
            on_disk.unclaimed.clear();
            on_disk.stale = false;
        }
        if on_disk.specs_stale || !on_disk.unclaimed_specs.is_empty() {
            if let Err(error) = disk_cache::save_specs(&on_disk.root, &self.spec_files) {
                tracing::debug!("could not write the spec parse cache: {error}");
            }
            on_disk.unclaimed_specs.clear();
            on_disk.specs_stale = false;
        }
    }
}

#[derive(Clone)]
struct CachedSourceFile {
    content_hash: u64,
    file_len: u64,
    modified_nanos: Option<u128>,
    content: Arc<str>,
    refs: Vec<ReqReference>,
    parse_warnings: Vec<ParseWarning>,
    code_units: Vec<CodeUnit>,
}

#[derive(Default)]
struct CacheStats {
    metadata_hits: usize,
    hash_hits: usize,
    misses: usize,
    reparsed: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ImplScanKey {
    project_root: PathBuf,
    include: Vec<String>,
    exclude: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SpecScanKey {
    project_root: PathBuf,
    include: Vec<String>,
}

#[derive(Default, Clone)]
struct CachedScanPaths {
    files: BTreeSet<PathBuf>,
}

type LspRange = (u32, u32, u32, u32);

struct SpecDiagnosticSource {
    definitions: Vec<(RuleId, LspRange)>,
    references: Vec<(String, RuleId, LspRange)>,
}

#[derive(Clone)]
struct SpecParse {
    rules: Vec<Arc<crate::ExtractedRule>>,
    diagnostics: Arc<SpecDiagnosticSource>,
}

#[derive(Clone)]
struct CachedSpecFile {
    content_hash: u64,
    file_len: u64,
    modified_nanos: Option<u128>,
    parsed: SpecParse,
}

/// Escape HTML special characters
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

// ============================================================================
// Rule Handler
// ============================================================================

/// Coverage status for a rule
#[derive(Debug, Clone)]
struct RuleCoverage {
    status: &'static str, // "covered", "partial", "stale", "uncovered"
    impl_refs: Vec<ApiCodeRef>,
    verify_refs: Vec<ApiCodeRef>,
}

/// @tracey:ignore-next-line
/// Custom inline code handler that transforms `r[rule.id]` into clickable links.
struct TraceyInlineCodeHandler {
    /// Spec name for URL generation
    spec_name: String,
    /// Implementation name for URL generation
    impl_name: String,
}

impl TraceyInlineCodeHandler {
    fn new(spec_name: String, impl_name: String) -> Self {
        Self {
            spec_name,
            impl_name,
        }
    }
}

impl InlineCodeHandler for TraceyInlineCodeHandler {
    fn render(&self, code: &str) -> Option<String> {
        let code = code.trim();

        // @tracey:ignore-next-line
        // Match r[rule.id] pattern
        if !code.starts_with("r[") || !code.ends_with(']') {
            return None;
        }

        // @tracey:ignore-next-line
        // Extract rule.id from r[rule.id]
        let rule_id = &code[2..code.len() - 1];

        // Validate it looks like a rule ID (alphanumeric, dots, dashes, underscores)
        if rule_id.is_empty()
            || !rule_id
                .chars()
                .all(|c| c.is_alphanumeric() || c == '.' || c == '-' || c == '_' || c == '+')
        {
            return None;
        }

        // Generate link: /{spec}/{impl}/spec#{REQ_ANCHOR_PREFIX}{rule_id}
        let anchor = req_anchor_id(rule_id);
        Some(format!(
            r#"<code><a href="/{}/{}/spec#{}" class="rule-ref">{}</a></code>"#,
            self.spec_name,
            self.impl_name,
            anchor,
            html_escape(code)
        ))
    }
}

/// Get devicon class for a file path based on extension.
///
/// Consults the central [`tracey_core`] language registry first; the residual
/// match below covers only extensions the registry doesn't (or can't) carry —
/// non-source file types and the ts/js row whose extensions map to *different*
/// icons.
fn devicon_class(path: &str) -> Option<&'static str> {
    let ext = path.rsplit('.').next()?;
    if let Some(class) = tracey_core::devicon_for_ext(ext) {
        return Some(class);
    }
    match ext {
        // C++ headers not in the registry row.
        "hh" | "hxx" => Some("devicon-cplusplus-plain"),
        // ts/js row leaves devicon=None because the icons differ per ext.
        "js" | "mjs" | "cjs" | "jsx" => Some("devicon-javascript-plain"),
        "ts" | "mts" | "cts" | "tsx" => Some("devicon-typescript-plain"),
        "svelte" => Some("devicon-svelte-plain"),
        // Lexer-only languages (no full registry row yet).
        "kt" | "kts" => Some("devicon-kotlin-plain"),
        "scala" => Some("devicon-scala-plain"),
        "groovy" => Some("devicon-groovy-plain"),
        "zig" => Some("devicon-zig-original"),
        // Config / data / markup / docs (never source-scanned).
        "json" => Some("devicon-json-plain"),
        "yaml" | "yml" => Some("devicon-yaml-plain"),
        "toml" => Some("devicon-toml-plain"),
        "xml" => Some("devicon-xml-plain"),
        "sql" => Some("devicon-postgresql-plain"),
        "html" | "htm" => Some("devicon-html5-plain"),
        "css" => Some("devicon-css3-plain"),
        "scss" | "sass" => Some("devicon-sass-original"),
        "md" | "markdown" => Some("devicon-markdown-original"),
        "typ" => Some("devicon-latex-original"),
        _ => None,
    }
}

// r[impl markdown.html.div] - rule wrapped in <div class="rule-container">
// r[impl markdown.html.anchor] - div has id="{REQ_ANCHOR_PREFIX}{rule.id}"
// r[impl markdown.html.link] - rule-badge links to the rule
//
/// Render the opening HTML for a requirement container with its coverage
/// badges. Shared between the markdown `ReqHandler` path and the typst HTML
/// pipeline (Phase 8). The close half is `tracey_core::REQ_CONTAINER_CLOSE`.
///
/// `source_file` must be an absolute path so editor-open links resolve.
fn rule_coverage_badge_html(
    rule: &ReqDefinition,
    coverage: Option<&RuleCoverage>,
    source_file: &str,
    spec_name: &str,
    impl_name: &str,
) -> String {
    let rule_id = rule.id.to_string();
    let status = coverage.map(|c| c.status).unwrap_or("uncovered");

    // Insert <wbr> after dots for better line breaking
    let display_id = rule_id.replace('.', ".<wbr>");

    // Build the badges that pierce the top border
    let mut badges_html = String::new();

    // r[impl dashboard.editing.copy.button]
    // r[impl dashboard.links.req-links]
    // Segmented badge group: copy button + requirement ID
    let anchor = &rule.anchor_id;
    badges_html.push_str(&format!(
        r#"<div class="req-badge-group"><button class="req-badge req-copy req-segment-left" data-req-id="{}" title="Copy requirement ID"><svg class="req-copy-icon" width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="9" width="13" height="13" rx="2" ry="2"></rect><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"></path></svg></button><a class="req-badge req-id req-segment-right" href="/{}/{}/spec#{}" data-rule="{}" data-source-file="{}" data-source-line="{}" title="{}">{}</a></div>"#,
        &rule_id,
        spec_name, impl_name, anchor, &rule_id, source_file, rule.line, &rule_id, display_id
    ));

    // Implementation / verification badges share identical rendering — only
    // the source slice, CSS class, and title prefix differ.
    let mut push_ref_badge = |refs: &[ApiCodeRef], class: &str, title: &str| {
        let Some(r) = refs.first() else { return };
        let filename = r.file.rsplit('/').next().unwrap_or(&r.file);
        let icon = devicon_class(&r.file)
            .map(|c| format!(r#"<i class="{c}"></i> "#))
            .unwrap_or_default();
        let count_suffix = if refs.len() > 1 {
            format!(" +{}", refs.len() - 1)
        } else {
            String::new()
        };
        // Serialize all refs as JSON for popup (manual, no serde)
        let all_refs_json = refs
            .iter()
            .map(|r| {
                format!(
                    r#"{{"file":"{}","line":{}}}"#,
                    r.file.replace('\\', "\\\\").replace('"', "\\\""),
                    r.line
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let all_refs_json = format!("[{}]", all_refs_json).replace('"', "&quot;");
        badges_html.push_str(&format!(
            r#"<a class="req-badge {class}" href="/{}/{}/sources/{}:{}" data-file="{}" data-line="{}" data-all-refs="{}" title="{title}: {}:{}">{icon}{}:{}{}</a>"#,
            spec_name, impl_name, r.file, r.line, r.file, r.line, all_refs_json, r.file, r.line, filename, r.line, count_suffix
        ));
    };
    if let Some(cov) = coverage {
        // r[impl dashboard.links.impl-refs]
        push_ref_badge(&cov.impl_refs, "req-impl", "Implementation");
        // r[impl dashboard.links.verify-refs]
        push_ref_badge(&cov.verify_refs, "req-test", "Test");
    }

    // Render the opening of the req container; the close half is the constant
    // `tracey_core::spec::REQ_CONTAINER_CLOSE` (`</div></div>`) emitted by the
    // spec backend.
    format!(
        r#"<div class="req-container req-{status}" id="{anchor}">
<div class="req-badges-left">{badges}</div>
<div class="req-content">"#,
        status = status,
        anchor = rule.anchor_id,
        badges = badges_html,
    )
}

// ============================================================================
// Data Building
// ============================================================================

/// Compute relative path from `from` to `to`, preserving ../ for cross-workspace paths
fn compute_relative_path(from: &Path, to: &Path) -> String {
    let from_components: Vec<_> = from.components().collect();
    let to_components: Vec<_> = to.components().collect();

    let mut common_len = 0;
    for (a, b) in from_components.iter().zip(to_components.iter()) {
        if a == b {
            common_len += 1;
        } else {
            break;
        }
    }

    // Build relative path: ../ for each component in from after common, then to components
    let mut result = PathBuf::new();
    for _ in common_len..from_components.len() {
        result.push("..");
    }
    for component in &to_components[common_len..] {
        result.push(component);
    }

    result.display().to_string()
}

fn supported_file_types() -> String {
    SUPPORTED_EXTENSIONS
        .iter()
        .map(|ext| format!(".{ext}"))
        .chain(CONTAINER_FILE_NAMES.iter().map(|name| name.to_string()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn relative_to_root(abs_root: &Path, path: &Path) -> String {
    path.strip_prefix(abs_root)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| compute_relative_path(abs_root, path))
}

/// File content overlay - maps absolute paths to content
/// Used by LSP to provide VFS content for open files
pub type FileOverlay = std::collections::HashMap<PathBuf, String>;

/// Read a file, checking the overlay first, then falling back to disk
///
/// r[impl daemon.vfs.priority]
async fn read_file_with_overlay(path: &Path, overlay: &FileOverlay) -> std::io::Result<String> {
    // Check overlay first (for open files in LSP)
    if let Some(content) = overlay.get(path) {
        return Ok(content.clone());
    }
    // Try canonicalized path too
    if !overlay.is_empty()
        && let Ok(canonical) = path.canonicalize()
        && let Some(content) = overlay.get(&canonical)
    {
        return Ok(content.clone());
    }
    // Fall back to disk (async)
    std::fs::read_to_string(path)
}

fn file_modified_nanos(modified: SystemTime) -> Option<u128> {
    modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos())
}

fn compute_content_hash(content: &str) -> u64 {
    simple_hash(content)
}

enum SourceLookup {
    Cached(Arc<CachedSourceFile>),
    Unparsed(UnparsedSourceFile),
}

struct UnparsedSourceFile {
    canonical: PathBuf,
    in_project: ProjectPath,
    content: String,
    content_hash: u64,
    file_len: u64,
    modified_nanos: Option<u128>,
}

impl UnparsedSourceFile {
    fn parse(self) -> (PathBuf, Arc<CachedSourceFile>) {
        let (units, extracted) =
            tracey_core::code_units::extract_file(&self.canonical, &self.in_project, &self.content);
        let reqs = Reqs::from_extracted(&self.canonical, extracted);
        let parsed = CachedSourceFile {
            content_hash: self.content_hash,
            file_len: self.file_len,
            modified_nanos: self.modified_nanos,
            content: Arc::from(self.content),
            refs: reqs.references,
            parse_warnings: reqs.warnings,
            code_units: units.units,
        };
        (self.canonical, Arc::new(parsed))
    }
}

async fn lookup_source_file(
    path: &Path,
    canonical: PathBuf,
    in_project: ProjectPath,
    overlay: &FileOverlay,
    cache: &mut BuildCache,
    stats: &mut CacheStats,
) -> std::io::Result<SourceLookup> {
    let overlay_content = overlay
        .get(path)
        .or_else(|| overlay.get(&canonical))
        .cloned();

    if let Some(content) = overlay_content {
        let content_hash = compute_content_hash(&content);
        if let Some(entry) = cache.source_files.get(&canonical)
            && entry.content_hash == content_hash
        {
            stats.hash_hits += 1;
            return Ok(SourceLookup::Cached(Arc::clone(entry)));
        }
        stats.misses += 1;
        stats.reparsed += 1;
        let file_len = content.len() as u64;
        return Ok(SourceLookup::Unparsed(UnparsedSourceFile {
            canonical,
            in_project,
            content,
            content_hash,
            file_len,
            modified_nanos: None,
        }));
    }

    let metadata = std::fs::metadata(&canonical)?;
    let file_len = metadata.len();
    let modified_nanos = metadata.modified().ok().and_then(file_modified_nanos);

    if let Some(entry) = cache.source_files.get(&canonical)
        && entry.file_len == file_len
        && entry.modified_nanos == modified_nanos
    {
        stats.metadata_hits += 1;
        return Ok(SourceLookup::Cached(Arc::clone(entry)));
    }

    let content = read_file_with_overlay(&canonical, overlay).await?;
    let content_hash = compute_content_hash(&content);

    if let Some(entry) = cache.source_files.get(&canonical)
        && entry.content_hash == content_hash
    {
        let mut updated = CachedSourceFile::clone(entry);
        updated.file_len = file_len;
        updated.modified_nanos = modified_nanos;
        let updated = Arc::new(updated);
        cache.source_files.insert(canonical, Arc::clone(&updated));
        stats.hash_hits += 1;
        return Ok(SourceLookup::Cached(updated));
    }

    if let Some(on_disk) = &mut cache.on_disk
        && let Some(parsed) = on_disk.unclaimed.remove(&canonical)
        && parsed.content_hash == content_hash
    {
        let file = Arc::new(CachedSourceFile {
            content_hash,
            file_len,
            modified_nanos,
            content: Arc::from(content),
            refs: parsed.refs,
            parse_warnings: parsed.parse_warnings,
            code_units: parsed.code_units,
        });
        cache.source_files.insert(canonical, Arc::clone(&file));
        stats.hash_hits += 1;
        return Ok(SourceLookup::Cached(file));
    }

    stats.misses += 1;
    stats.reparsed += 1;
    Ok(SourceLookup::Unparsed(UnparsedSourceFile {
        canonical,
        in_project,
        content,
        content_hash,
        file_len,
        modified_nanos,
    }))
}

#[derive(Clone)]
struct ScanRootPattern {
    root: PathBuf,
    /// `root` as written in the config, relative to the project root (e.g.
    /// `crates`, `../marq`). Exclude patterns are matched against paths in
    /// this form.
    base: PathBuf,
    matcher: globset::GlobMatcher,
    exact_file: bool,
}

struct WalkedFile {
    path: PathBuf,
    is_symlink: bool,
}

#[derive(Default)]
struct WalkMemo {
    walks: HashMap<(PathBuf, bool), Arc<Vec<WalkedFile>>>,
    directories: HashMap<PathBuf, PathBuf>,
}

impl WalkMemo {
    fn prefetch(&mut self, keys: &[(PathBuf, bool)]) {
        let mut pending: Vec<&(PathBuf, bool)> = Vec::new();
        for key in keys {
            if !self.walks.contains_key(key) && !pending.contains(&key) {
                pending.push(key);
            }
        }
        for exact_file in [false, true] {
            let mut remaining: Vec<PathBuf> = pending
                .iter()
                .filter(|(_, exact)| *exact == exact_file)
                .map(|(root, _)| root.clone())
                .collect();
            while !remaining.is_empty() {
                let mut group: Vec<PathBuf> = Vec::new();
                let mut rest: Vec<PathBuf> = Vec::new();
                for root in remaining {
                    if group
                        .iter()
                        .any(|kept| root.starts_with(kept) || kept.starts_with(&root))
                    {
                        rest.push(root);
                    } else {
                        group.push(root);
                    }
                }
                self.walk_group(group, exact_file);
                remaining = rest;
            }
        }
    }

    fn walk_group(&mut self, roots: Vec<PathBuf>, exact_file: bool) {
        let mut builder = project_walker(&roots[0]);
        for root in &roots[1..] {
            builder.add(root);
        }
        let mut found: Vec<Vec<WalkedFile>> = roots.iter().map(|_| Vec::new()).collect();
        for entry in builder
            .max_depth(exact_file.then_some(1))
            .build()
            .flatten()
            .filter(|entry| entry.file_type().is_some_and(|ft| ft.is_file()))
        {
            if let Some(index) = roots.iter().position(|root| entry.path().starts_with(root)) {
                found[index].push(WalkedFile {
                    is_symlink: entry.path_is_symlink(),
                    path: entry.into_path(),
                });
            }
        }
        for (root, files) in roots.into_iter().zip(found) {
            self.walks.insert((root, exact_file), Arc::new(files));
        }
    }

    fn files(&mut self, pattern: &ScanRootPattern) -> Arc<Vec<WalkedFile>> {
        if !self
            .walks
            .contains_key(&(pattern.root.clone(), pattern.exact_file))
        {
            self.prefetch(&[(pattern.root.clone(), pattern.exact_file)]);
        }
        Arc::clone(&self.walks[&(pattern.root.clone(), pattern.exact_file)])
    }

    fn canonical(&mut self, file: &WalkedFile) -> PathBuf {
        if !file.is_symlink
            && let (Some(parent), Some(name)) = (file.path.parent(), file.path.file_name())
        {
            let directory = self
                .directories
                .entry(parent.to_path_buf())
                .or_insert_with(|| {
                    parent
                        .canonicalize()
                        .unwrap_or_else(|_| parent.to_path_buf())
                });
            return directory.join(name);
        }
        file.path
            .canonicalize()
            .unwrap_or_else(|_| file.path.clone())
    }
}

fn project_walker(root: &Path) -> ignore::WalkBuilder {
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .follow_links(true)
        .hidden(false)
        .git_ignore(true)
        .filter_entry(|entry| entry.file_name() != ".git");
    builder
}

/// Split a glob pattern into (directory_prefix, glob_suffix).
///
/// The directory prefix is the longest run of whole path components before
/// the first glob metacharacter (`*`, `?`, `[`, `{`), so that the walker can
/// start from a narrowed root instead of scanning the entire project tree.
/// A partial component such as `parse_` in `tests/parse_*.rs` stays in the
/// suffix.
fn split_glob_prefix(pattern: &str) -> (&str, &str) {
    match pattern.find(['*', '?', '[', '{']) {
        Some(wildcard_pos) => match pattern[..wildcard_pos].rfind('/') {
            Some(slash) => (
                pattern[..slash].trim_end_matches('/'),
                &pattern[slash + 1..],
            ),
            None => ("", pattern),
        },
        // No wildcards — exact path
        None => (pattern, ""),
    }
}

struct ScanRootSpec {
    pattern: String,
    root: PathBuf,
    base: PathBuf,
    glob: String,
    exact_file: bool,
}

fn resolve_scan_roots(
    project_root: &Path,
    include: &[String],
) -> Vec<std::result::Result<ScanRootSpec, String>> {
    if include.is_empty() {
        return vec![Ok(ScanRootSpec {
            pattern: String::new(),
            root: project_root.to_path_buf(),
            base: PathBuf::new(),
            glob: "**/*".to_string(),
            exact_file: false,
        })];
    }

    let mut specs = Vec::new();
    for pattern in include {
        let (base_path, glob_suffix) = split_glob_prefix(pattern);

        let mut base = PathBuf::from(base_path);
        let mut resolved_root = if base_path.is_empty() {
            project_root.to_path_buf()
        } else {
            project_root.join(base_path)
        };

        if !base_path.is_empty() && !resolved_root.exists() {
            specs.push(Err(format!(
                "Warning: Path not found: {}\n  Pattern: {}",
                resolved_root.display(),
                pattern
            )));
            continue;
        }

        // For exact-file patterns (e.g. "justfile"), anchor at parent and match file name.
        // For exact-directory patterns, match everything under the directory.
        let exact_file = glob_suffix.is_empty() && resolved_root.is_file();
        let effective_glob = if exact_file {
            let file_name = match resolved_root.file_name() {
                Some(name) => name.to_string_lossy().to_string(),
                None => {
                    specs.push(Err(format!(
                        "Warning: Could not determine file name for include path '{}'",
                        pattern
                    )));
                    continue;
                }
            };
            base = base.parent().map(Path::to_path_buf).unwrap_or_default();
            resolved_root = match resolved_root.parent() {
                Some(parent) => parent.to_path_buf(),
                None => {
                    specs.push(Err(format!(
                        "Warning: Could not determine parent directory for include path '{}'",
                        pattern
                    )));
                    continue;
                }
            };
            file_name
        } else if glob_suffix.is_empty() {
            "**/*".to_string()
        } else {
            glob_suffix.to_string()
        };

        specs.push(Ok(ScanRootSpec {
            pattern: pattern.clone(),
            root: resolved_root,
            base,
            glob: effective_glob,
            exact_file,
        }));
    }
    specs
}

fn build_scan_roots(
    project_root: &Path,
    include: &[String],
) -> (Vec<ScanRootPattern>, Vec<String>) {
    let mut roots = Vec::new();
    let mut warnings = Vec::new();

    for spec in resolve_scan_roots(project_root, include) {
        let spec = match spec {
            Ok(spec) => spec,
            Err(warning) => {
                warnings.push(warning);
                continue;
            }
        };
        let matcher = match globset::Glob::new(&spec.glob) {
            Ok(glob) => glob.compile_matcher(),
            Err(e) => {
                warnings.push(format!(
                    "Warning: Invalid glob pattern '{}': {}",
                    spec.pattern, e
                ));
                continue;
            }
        };
        roots.push(ScanRootPattern {
            root: spec.root,
            base: spec.base,
            matcher,
            exact_file: spec.exact_file,
        });
    }

    (roots, warnings)
}

fn path_matches_root_pattern(path: &Path, root_pattern: &ScanRootPattern) -> bool {
    let Ok(relative) = path.strip_prefix(&root_pattern.root) else {
        return false;
    };
    root_pattern.matcher.is_match(relative)
}

fn path_matches_any_root(path: &Path, roots: &[ScanRootPattern]) -> bool {
    roots.iter().any(|r| path_matches_root_pattern(path, r))
}

/// How a path matched the `exclude` patterns.
#[derive(Debug, PartialEq, Eq)]
enum ExcludeMatch {
    /// A pattern matched the project-relative path, as documented.
    ProjectRelative,
    /// Deprecated: a pattern only matched the path relative to an include
    /// pattern's directory prefix (`fixtures/**` for `tests/**/*.rs`).
    /// Carries the pattern and the prefix it was resolved against.
    Legacy { pattern: String, base: PathBuf },
}

/// Match `path` against the `exclude` patterns.
///
/// Patterns are written relative to the project root, like `include`
/// patterns (`crates/foo/tests/fixtures/**`, `../marq/target/**`). Older
/// releases matched them relative to the include pattern's directory
/// prefix instead; that form still matches, as [`ExcludeMatch::Legacy`],
/// so callers can warn about it.
fn exclude_match(
    path: &Path,
    roots: &[ScanRootPattern],
    matchers: &[(&String, globset::GlobMatcher)],
) -> Option<ExcludeMatch> {
    if matchers.is_empty() {
        return None;
    }
    let candidates: Vec<(&ScanRootPattern, &Path)> = roots
        .iter()
        .filter_map(|r| Some((r, path.strip_prefix(&r.root).ok()?)))
        .collect();

    for (r, relative) in &candidates {
        let project_relative = r.base.join(relative);
        if matchers.iter().any(|(_, m)| m.is_match(&project_relative)) {
            return Some(ExcludeMatch::ProjectRelative);
        }
    }
    for (r, relative) in &candidates {
        if let Some((pattern, _)) = matchers.iter().find(|(_, m)| m.is_match(relative)) {
            return Some(ExcludeMatch::Legacy {
                pattern: (*pattern).clone(),
                base: r.base.clone(),
            });
        }
    }
    None
}

fn compile_excludes(exclude: &[String]) -> Vec<(&String, globset::GlobMatcher)> {
    exclude
        .iter()
        .filter_map(|p| Some((p, globset::Glob::new(p).ok()?.compile_matcher())))
        .collect()
}

/// True if `path` matches one of the `exclude` patterns, in either form.
fn path_matches_excludes(path: &Path, roots: &[ScanRootPattern], exclude: &[String]) -> bool {
    exclude_match(path, roots, &compile_excludes(exclude)).is_some()
}

/// Deprecation warning for an `exclude` pattern that only matched relative
/// to an include pattern's directory prefix.
fn legacy_exclude_warning(pattern: &str, base: &Path) -> String {
    let rewritten = base.join(pattern);
    format!(
        "Warning: exclude pattern '{pattern}' only matched relative to the include directory '{}'.\n  \
         Exclude patterns are relative to the project root; write '{}' instead.\n  \
         Matching relative to the include directory is deprecated and will be removed.",
        base.display(),
        rewritten.display()
    )
}

fn full_walk_for_roots(
    roots: &[ScanRootPattern],
    include_supported_ext_only: bool,
    include_spec_only: bool,
    exclude: &[String],
    memo: &mut WalkMemo,
) -> (BTreeSet<PathBuf>, Vec<String>) {
    let mut out = BTreeSet::new();
    let mut legacy_excludes: BTreeSet<(String, PathBuf)> = BTreeSet::new();
    let matchers = compile_excludes(exclude);
    for root_pattern in roots {
        let walked = memo.files(root_pattern);
        for file in walked.iter() {
            let path = file.path.as_path();
            if include_spec_only && path.extension().is_none_or(|ext| !is_spec_extension(ext)) {
                continue;
            }
            if include_supported_ext_only && !is_supported_file(path) {
                continue;
            }
            if !path_matches_root_pattern(path, root_pattern) {
                continue;
            }
            match exclude_match(path, roots, &matchers) {
                Some(ExcludeMatch::ProjectRelative) => continue,
                Some(ExcludeMatch::Legacy { pattern, base }) => {
                    legacy_excludes.insert((pattern, base));
                    continue;
                }
                None => {}
            }
            out.insert(memo.canonical(file));
        }
    }
    let warnings = legacy_excludes
        .iter()
        .map(|(pattern, base)| legacy_exclude_warning(pattern, base))
        .collect();
    (out, warnings)
}

fn update_cached_scan_paths(
    existing: &mut CachedScanPaths,
    roots: &[ScanRootPattern],
    changed_files: &[PathBuf],
    include_supported_ext_only: bool,
    include_spec_only: bool,
    exclude: &[String],
) {
    for changed in changed_files {
        let exists = changed.exists();
        let ext_ok = if include_spec_only {
            changed.extension().is_some_and(is_spec_extension)
        } else if include_supported_ext_only {
            is_supported_file(changed)
        } else {
            true
        };
        let included = ext_ok
            && path_matches_any_root(changed, roots)
            && !path_matches_excludes(changed, roots, exclude);
        let canonical = changed
            .canonicalize()
            .unwrap_or_else(|_| changed.to_path_buf());

        if exists && included {
            existing.files.insert(canonical);
        } else {
            existing.files.remove(&canonical);
        }
    }
}

fn get_cached_impl_scan_paths(
    project_root: &Path,
    include: &[String],
    exclude: &[String],
    changed_files: &[PathBuf],
    cache: &mut BuildCache,
    memo: &mut WalkMemo,
) -> (BTreeSet<PathBuf>, Vec<String>, bool) {
    let key = ImplScanKey {
        project_root: project_root.to_path_buf(),
        include: include.to_vec(),
        exclude: exclude.to_vec(),
    };
    let (roots, mut warnings) = build_scan_roots(project_root, include);
    let entry = cache.impl_scan_paths.entry(key).or_default();
    let did_full_walk;
    if !entry.files.is_empty() && !changed_files.is_empty() {
        update_cached_scan_paths(entry, &roots, changed_files, false, false, exclude);
        did_full_walk = false;
    } else {
        let (files, exclude_warnings) = full_walk_for_roots(&roots, false, false, exclude, memo);
        entry.files = files;
        warnings.extend(exclude_warnings);
        did_full_walk = true;
    }
    (entry.files.clone(), warnings, did_full_walk)
}

fn get_cached_spec_scan_paths(
    project_root: &Path,
    include: &[String],
    changed_files: &[PathBuf],
    cache: &mut BuildCache,
    memo: &mut WalkMemo,
) -> (BTreeSet<PathBuf>, Vec<String>, bool) {
    let key = SpecScanKey {
        project_root: project_root.to_path_buf(),
        include: include.to_vec(),
    };
    let (roots, warnings) = build_scan_roots(project_root, include);
    let entry = cache.spec_scan_paths.entry(key).or_default();
    let did_full_walk;
    if !entry.files.is_empty() && !changed_files.is_empty() {
        update_cached_scan_paths(entry, &roots, changed_files, false, true, &[]);
        did_full_walk = false;
    } else {
        entry.files = full_walk_for_roots(&roots, false, true, &[], memo).0;
        did_full_walk = true;
    }
    (entry.files.clone(), warnings, did_full_walk)
}

fn spec_diagnostic_source(doc: &tracey_core::SpecDoc, content: &str) -> SpecDiagnosticSource {
    let lines = LineIndex::new(content);
    SpecDiagnosticSource {
        definitions: doc
            .reqs
            .iter()
            .filter_map(|def| {
                let rule_id = parse_rule_id(&def.id.to_string())?;
                Some((
                    rule_id,
                    lines.range(def.marker_span.offset, def.marker_span.length),
                ))
            })
            .collect(),
        references: doc
            .inline_code_spans
            .iter()
            .filter_map(|code_span| {
                let (prefix, req_id) = parse_inline_rule_reference(&code_span.content)?;
                Some((
                    prefix,
                    req_id,
                    lines.range(code_span.span.offset, code_span.span.length),
                ))
            })
            .collect(),
    }
}

async fn extract_spec_rules_cached(
    project_root: &Path,
    path: &Path,
    canonical: PathBuf,
    overlay: &FileOverlay,
    cache: &mut BuildCache,
    quiet: bool,
    stats: &mut CacheStats,
) -> Result<SpecParse> {
    let overlay_content = overlay
        .get(path)
        .or_else(|| overlay.get(&canonical))
        .cloned();
    let overlay_is_present = overlay_content.is_some();

    let (content, file_len, modified_nanos) = if let Some(content) = overlay_content {
        let len = content.len() as u64;
        (content, len, None)
    } else {
        let metadata = std::fs::metadata(&canonical).ok();
        let file_len = metadata.as_ref().map_or(0, std::fs::Metadata::len);
        let modified_nanos = metadata
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(file_modified_nanos);
        (
            read_file_with_overlay(&canonical, overlay).await?,
            file_len,
            modified_nanos,
        )
    };

    let content_hash = compute_content_hash(&content);
    if let Some(entry) = cache.spec_files.get(&canonical) {
        if !overlay_is_present
            && entry.file_len == file_len
            && entry.modified_nanos == modified_nanos
        {
            stats.metadata_hits += 1;
            return Ok(entry.parsed.clone());
        }
        if entry.content_hash == content_hash {
            let updated = CachedSpecFile {
                content_hash,
                file_len,
                modified_nanos,
                parsed: entry.parsed.clone(),
            };
            cache.spec_files.insert(canonical, updated.clone());
            stats.hash_hits += 1;
            return Ok(updated.parsed);
        }
    }

    let relative_display = if let Ok(rel) = canonical.strip_prefix(project_root) {
        rel.display().to_string()
    } else {
        compute_relative_path(project_root, &canonical)
    };

    if let Some(on_disk) = &mut cache.on_disk
        && let Some(stored) = on_disk.unclaimed_specs.remove(&canonical)
        && stored.content_hash == content_hash
    {
        if !quiet && !stored.parse.rules.is_empty() {
            eprintln!(
                "   {} {} requirements from {}",
                "Found".green(),
                stored.parse.rules.len(),
                relative_display
            );
        }
        cache.spec_files.insert(
            canonical,
            CachedSpecFile {
                content_hash,
                file_len,
                modified_nanos,
                parsed: stored.parse.clone(),
            },
        );
        stats.hash_hits += 1;
        return Ok(stored.parse);
    }

    let fmt = SpecFormat::from_path(&canonical).unwrap_or(SpecFormat::Markdown);
    let (doc, flow_steps) = parse_spec_with_flow_steps(fmt, &content)
        .await
        .map_err(|e| eyre::eyre!("Failed to process {}: {}", canonical.display(), e))?;

    let diagnostics = Arc::new(spec_diagnostic_source(&doc, &content));
    let extracted =
        crate::doc_to_extracted_rules(doc, flow_steps, &content, fmt, &relative_display)?;

    if !quiet && !extracted.is_empty() {
        eprintln!(
            "   {} {} requirements from {}",
            "Found".green(),
            extracted.len(),
            relative_display
        );
    }

    let parsed = SpecParse {
        rules: extracted.into_iter().map(Arc::new).collect(),
        diagnostics,
    };
    cache.spec_files.insert(
        canonical,
        CachedSpecFile {
            content_hash,
            file_len,
            modified_nanos,
            parsed: parsed.clone(),
        },
    );
    if let Some(on_disk) = &mut cache.on_disk {
        on_disk.specs_stale = true;
    }
    stats.misses += 1;
    stats.reparsed += 1;
    Ok(parsed)
}

struct LoadedSpecRules {
    rules: Vec<Arc<crate::ExtractedRule>>,
    paths: Vec<PathBuf>,
    diagnostics: Vec<(PathBuf, Arc<SpecDiagnosticSource>)>,
    did_full_walk: bool,
}

async fn load_rules_from_includes_cached(
    project_root: &Path,
    include_patterns: &[String],
    overlay: &FileOverlay,
    cache: &mut BuildCache,
    quiet: bool,
    changed_files: &[PathBuf],
    stats: &mut CacheStats,
    memo: &mut WalkMemo,
) -> Result<LoadedSpecRules> {
    let (mut spec_paths, _warnings, did_full_walk) =
        get_cached_spec_scan_paths(project_root, include_patterns, changed_files, cache, memo);
    let spec_roots = if overlay.is_empty() {
        Vec::new()
    } else {
        build_scan_roots(project_root, include_patterns).0
    };
    let mut overlay_added: BTreeSet<PathBuf> = BTreeSet::new();
    for overlay_path in overlay.keys() {
        if overlay_path
            .extension()
            .is_none_or(|ext| !is_spec_extension(ext))
        {
            continue;
        }
        if path_matches_any_root(overlay_path, &spec_roots) {
            spec_paths.insert(overlay_path.clone());
            overlay_added.insert(overlay_path.clone());
        }
    }

    let mut all_rules = Vec::new();
    let mut diagnostics = Vec::new();
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    let collected_paths: Vec<PathBuf> = spec_paths.into_iter().collect();
    for path in &collected_paths {
        let canonical = if overlay_added.contains(path) {
            path.canonicalize().unwrap_or_else(|_| path.clone())
        } else {
            path.clone()
        };
        let parsed =
            extract_spec_rules_cached(project_root, path, canonical, overlay, cache, quiet, stats)
                .await?;
        for rule in parsed.rules {
            let id = rule.def.id.to_string();
            if seen_ids.contains(&id) {
                eyre::bail!(
                    "Duplicate requirement '{}' found in {}",
                    rule.def.id.red(),
                    rule.source_file
                );
            }
            seen_ids.insert(id);
            all_rules.push(rule);
        }
        diagnostics.push((path.clone(), parsed.diagnostics));
    }
    Ok(LoadedSpecRules {
        rules: all_rules,
        paths: collected_paths,
        diagnostics,
        did_full_walk,
    })
}

async fn scan_impl_files(
    project_root: &Path,
    include: &[String],
    exclude: &[String],
    overlay: &FileOverlay,
    cache: &mut BuildCache,
    changed_files: &[PathBuf],
    stats: &mut CacheStats,
    memo: &mut WalkMemo,
) -> (
    Vec<ReqReference>,
    Vec<ParseWarning>,
    Vec<(PathBuf, String)>,
    Vec<String>,
    BTreeMap<PathBuf, Vec<CodeUnit>>,
    BTreeMap<PathBuf, Arc<str>>,
    BTreeMap<PathBuf, Reqs>,
    bool,
) {
    let (mut files, mut warnings, did_full_walk) =
        get_cached_impl_scan_paths(project_root, include, exclude, changed_files, cache, memo);
    let impl_roots = if overlay.is_empty() {
        Vec::new()
    } else {
        build_scan_roots(project_root, include).0
    };
    let mut overlay_added: BTreeSet<PathBuf> = BTreeSet::new();
    for overlay_path in overlay.keys() {
        if path_matches_any_root(overlay_path, &impl_roots)
            && !path_matches_excludes(overlay_path, &impl_roots, exclude)
        {
            files.insert(overlay_path.clone());
            overlay_added.insert(overlay_path.clone());
        }
    }
    let mut refs = Vec::new();
    let mut parse_warnings = Vec::new();
    let mut parse_failures = Vec::new();
    let mut code_units_by_file: BTreeMap<PathBuf, Vec<CodeUnit>> = BTreeMap::new();
    let mut file_contents: BTreeMap<PathBuf, Arc<str>> = BTreeMap::new();
    let mut reqs_by_file: BTreeMap<PathBuf, Reqs> = BTreeMap::new();
    let mut looked_up: Vec<(PathBuf, Result<SourceLookup, String>)> = Vec::new();
    let abs_root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    for path in files {
        let found = if is_supported_file(&path) {
            let (canonical, in_project) = if overlay_added.contains(&path) {
                let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
                let in_project = ProjectPath::of(&abs_root, &canonical);
                (canonical, in_project)
            } else {
                (path.clone(), ProjectPath::of(project_root, &path))
            };
            lookup_source_file(&path, canonical, in_project, overlay, cache, stats)
                .await
                .map_err(|err| format!("failed to read/parse file: {err}"))
        } else {
            let (reason, file_type) = match path.extension() {
                Some(ext) => (
                    format!("unsupported file extension '.{}'", ext.to_string_lossy()),
                    format!("extension '.{}'", ext.to_string_lossy()),
                ),
                None => ("file has no extension".to_string(), "no extension".to_string()),
            };
            // r[impl config.impl.include.unreadable-type-warning]
            warnings.push(format!(
                "Warning: '{}' matches an include or test_include pattern, but the tracer cannot read marks in files of that type ({file_type})",
                relative_to_root(&abs_root, &path)
            ));
            Err(reason)
        };
        looked_up.push((path, found));
    }
    let scanned: Vec<(
        PathBuf,
        Result<(Option<PathBuf>, Arc<CachedSourceFile>), String>,
    )> = {
        use rayon::prelude::*;
        let resolve = |(path, found): (PathBuf, Result<SourceLookup, String>)| {
            let file = found.map(|lookup| match lookup {
                SourceLookup::Cached(file) => (None, file),
                SourceLookup::Unparsed(unparsed) => {
                    let (canonical, file) = unparsed.parse();
                    (Some(canonical), file)
                }
            });
            (path, file)
        };
        if looked_up
            .iter()
            .any(|(_, found)| matches!(found, Ok(SourceLookup::Unparsed(_))))
        {
            looked_up.into_par_iter().map(resolve).collect()
        } else {
            looked_up.into_iter().map(resolve).collect()
        }
    };
    for (path, file) in scanned {
        match file {
            Ok((fresh, parsed)) => {
                if let Some(canonical) = fresh {
                    cache.source_files.insert(canonical, Arc::clone(&parsed));
                    if let Some(on_disk) = &mut cache.on_disk {
                        on_disk.stale = true;
                    }
                }
                reqs_by_file.insert(
                    path.clone(),
                    Reqs {
                        references: parsed.refs.clone(),
                        warnings: parsed.parse_warnings.clone(),
                    },
                );
                refs.extend(parsed.refs.iter().cloned());
                parse_warnings.extend(parsed.parse_warnings.iter().cloned());
                if !parsed.code_units.is_empty() {
                    code_units_by_file.insert(path.clone(), parsed.code_units.clone());
                }
                file_contents.insert(path, Arc::clone(&parsed.content));
            }
            Err(message) => parse_failures.push((path, message)),
        }
    }
    (
        refs,
        parse_warnings,
        parse_failures,
        warnings,
        code_units_by_file,
        file_contents,
        reqs_by_file,
        did_full_walk,
    )
}

struct ImplComputedOutput {
    impl_name: String,
    api_rules: Vec<ApiRule>,
    all_search_rules: Vec<search::RuleEntry>,
    impl_code_units: BTreeMap<PathBuf, Vec<CodeUnit>>,
    reverse_data: ApiReverseData,
    refs_len: usize,
    code_files: usize,
    total_units: usize,
    covered_units: usize,
    forward_elapsed_ms: u128,
    reverse_elapsed_ms: u128,
    elapsed_ms: u128,
}

const STALE_IMPLEMENTATION_MUST_CHANGE_PREFIX: &str = "Implementation must be changed to match updated rule text — and ONLY ONCE THAT'S DONE must the code annotation be bumped";

#[derive(Debug, Clone, PartialEq, Eq)]
enum KnownRuleMatch {
    Exact,
    Stale(RuleId),
    Missing,
}

fn classify_reference_against_known_rules(
    reference_id: &RuleId,
    known_rule_ids: &[RuleId],
) -> KnownRuleMatch {
    let mut stale_target: Option<RuleId> = None;

    for rule_id in known_rule_ids {
        match classify_reference_for_rule(rule_id, reference_id) {
            RuleIdMatch::Exact => return KnownRuleMatch::Exact,
            RuleIdMatch::Stale => {
                stale_target = Some(rule_id.clone());
            }
            RuleIdMatch::NoMatch => {}
        }
    }

    if let Some(rule_id) = stale_target {
        KnownRuleMatch::Stale(rule_id)
    } else {
        KnownRuleMatch::Missing
    }
}

fn stale_diagnostic_message_short(
    reference_rule_id: &RuleId,
    current_rule: Option<&ApiRule>,
) -> String {
    let mut message = String::from(STALE_IMPLEMENTATION_MUST_CHANGE_PREFIX);
    if let Some(current_rule) = current_rule {
        message.push_str(&format!(
            ". Reference '{}' is stale; current rule is '{}'.",
            reference_rule_id, current_rule.id
        ));
    } else {
        message.push_str(". The referenced annotation is stale, but the latest matching rule could not be loaded.");
    }
    message
}

fn unknown_rule_message_with_context(
    prefix: &str,
    verb: &RefVerb,
    reference_id: &RuleId,
    known_rule_ids: &[RuleId],
) -> String {
    let suggestions = suggest_similar_rule_ids(reference_id, known_rule_ids, 3);
    let reference = format!("{}[{} {}]", prefix, verb, reference_id);
    if suggestions.is_empty() {
        format!("Unknown rule reference {}", reference)
    } else {
        format!(
            "Unknown rule reference {} (did you mean: {})",
            reference,
            suggestions
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

// r[impl ref.syntax.req-id]
fn is_valid_rule_id(id: &RuleId) -> bool {
    let base_id = &id.base;
    for segment in base_id.split('.') {
        if segment.is_empty() {
            return false;
        }
        if !segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return false;
        }
    }
    true
}

fn detect_circular_dependencies(forward_data: &ApiSpecForward) -> Vec<Vec<RuleId>> {
    use std::collections::{HashMap, HashSet};

    let mut graph: HashMap<RuleId, Vec<RuleId>> = HashMap::new();
    for rule in &forward_data.rules {
        graph.entry(rule.id.clone()).or_default();
    }

    let mut cycles = Vec::new();
    let mut visited = HashSet::new();
    let mut rec_stack = HashSet::new();
    let mut path = Vec::new();

    fn dfs(
        node: &RuleId,
        graph: &HashMap<RuleId, Vec<RuleId>>,
        visited: &mut HashSet<RuleId>,
        rec_stack: &mut HashSet<RuleId>,
        path: &mut Vec<RuleId>,
        cycles: &mut Vec<Vec<RuleId>>,
    ) {
        visited.insert(node.clone());
        rec_stack.insert(node.clone());
        path.push(node.clone());

        if let Some(neighbors) = graph.get(node) {
            for neighbor in neighbors {
                if !visited.contains(neighbor) {
                    dfs(neighbor, graph, visited, rec_stack, path, cycles);
                } else if rec_stack.contains(neighbor) {
                    let cycle_start = path.iter().position(|n| n == neighbor).unwrap_or(0);
                    let mut cycle: Vec<RuleId> = path[cycle_start..].to_vec();
                    cycle.push(neighbor.clone());
                    cycles.push(cycle);
                }
            }
        }

        path.pop();
        rec_stack.remove(node);
    }

    for node in graph.keys().cloned().collect::<Vec<_>>() {
        if !visited.contains(&node) {
            dfs(
                &node,
                &graph,
                &mut visited,
                &mut rec_stack,
                &mut path,
                &mut cycles,
            );
        }
    }

    cycles
}

struct LineIndex<'a> {
    content: &'a str,
    line_starts: std::cell::OnceCell<Vec<usize>>,
}

impl<'a> LineIndex<'a> {
    fn new(content: &'a str) -> Self {
        LineIndex {
            content,
            line_starts: std::cell::OnceCell::new(),
        }
    }

    fn line_starts(&self) -> &[usize] {
        self.line_starts.get_or_init(|| {
            std::iter::once(0)
                .chain(
                    self.content
                        .bytes()
                        .enumerate()
                        .filter(|(_, byte)| *byte == b'\n')
                        .map(|(i, _)| i + 1),
                )
                .collect()
        })
    }

    fn position(&self, offset: usize) -> (u32, u32) {
        let line_starts = self.line_starts();
        let line = line_starts.partition_point(|&start| start <= offset) - 1;
        let column = self.content[line_starts[line]..offset].chars().count();
        (line as u32, column as u32)
    }

    fn character_at(&self, offset: usize) -> Option<(u32, u32)> {
        (offset < self.content.len() && self.content.is_char_boundary(offset))
            .then(|| self.position(offset))
    }

    fn range(&self, offset: usize, length: usize) -> (u32, u32, u32, u32) {
        let end_of_file = self.position(self.content.len());
        match (
            self.character_at(offset),
            self.character_at(offset.saturating_add(length)),
        ) {
            (start, Some(end)) => {
                let (start_line, start_char) = start.unwrap_or((0, 0));
                (start_line, start_char, end.0, end.1)
            }
            (Some(start), None) => (start.0, start.1, end_of_file.0, end_of_file.1),
            (None, None) => (end_of_file.0, end_of_file.1, end_of_file.0, end_of_file.1),
        }
    }
}

struct SourceDiagnosticContext {
    known_prefixes: std::collections::HashSet<String>,
    known_rules_by_prefix: HashMap<String, Vec<RuleId>>,
    rules_by_id: HashMap<RuleId, ApiRule>,
}

#[derive(Debug, Clone)]
enum SourceDiagnosticIssueCode {
    UnknownPrefix,
    Stale { current_rule_id: RuleId },
    UnknownRequirement,
    RetiredRequirement,
    ImplInTestFile,
    ParseWarning,
}

#[derive(Debug, Clone)]
struct SourceDiagnosticIssue {
    code: SourceDiagnosticIssueCode,
    message: String,
    line: usize,
    start_line: u32,
    start_char: u32,
    end_line: u32,
    end_char: u32,
    reference_rule_id: Option<RuleId>,
    reference_text: Option<String>,
}

fn build_source_diagnostic_context(
    config: &ApiConfig,
    forward_by_impl: &BTreeMap<ImplKey, ApiSpecForward>,
) -> SourceDiagnosticContext {
    let known_prefixes: std::collections::HashSet<String> =
        config.specs.iter().map(|s| s.prefix.clone()).collect();

    let mut known_rules_by_prefix: HashMap<String, Vec<RuleId>> = HashMap::new();
    let mut rules_by_id: HashMap<RuleId, ApiRule> = HashMap::new();
    for spec_cfg in &config.specs {
        let rule_ids = known_rules_by_prefix
            .entry(spec_cfg.prefix.clone())
            .or_default();
        for ((spec_name, _), forward_data) in forward_by_impl {
            if spec_name == &spec_cfg.name {
                for rule in &forward_data.rules {
                    rule_ids.push(rule.id.clone());
                    rules_by_id
                        .entry(rule.id.clone())
                        .or_insert_with(|| rule.clone());
                }
            }
        }
    }

    SourceDiagnosticContext {
        known_prefixes,
        known_rules_by_prefix,
        rules_by_id,
    }
}

fn collect_source_diagnostic_issues(
    content: &str,
    reqs: &Reqs,
    is_test: bool,
    ctx: &SourceDiagnosticContext,
) -> Vec<SourceDiagnosticIssue> {
    if ctx.known_prefixes.is_empty() {
        return Vec::new();
    }

    let mut diagnostics = Vec::new();
    let lines = LineIndex::new(content);

    for reference in &reqs.references {
        let (start_line, start_char, end_line, end_char) =
            lines.range(reference.span.offset, reference.span.length);

        if !ctx.known_prefixes.contains(reference.prefix.as_str()) {
            if !source_reference_uses_explicit_verb(
                content,
                reference.span.offset,
                reference.span.length,
                &reference.prefix,
            ) {
                continue;
            }
            diagnostics.push(SourceDiagnosticIssue {
                code: SourceDiagnosticIssueCode::UnknownPrefix,
                message: format!("Unknown prefix: '{}'", reference.prefix),
                line: reference.line,
                start_line,
                start_char,
                end_line,
                end_char,
                reference_rule_id: None,
                reference_text: None,
            });
            continue;
        }

        let known_for_prefix = ctx
            .known_rules_by_prefix
            .get(reference.prefix.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let classification =
            classify_reference_against_known_rules(&reference.req_id, known_for_prefix);
        let retired_rule = match &classification {
            KnownRuleMatch::Exact => Some(&reference.req_id),
            KnownRuleMatch::Stale(current_rule_id) => Some(current_rule_id),
            KnownRuleMatch::Missing => None,
        }
        .filter(|id| {
            ctx.rules_by_id.get(*id).is_some_and(|rule| {
                rule.status.as_deref() == Some(marq::ReqStatus::Removed.as_str())
            })
        })
        .cloned();
        match classification {
            _ if retired_rule.is_some() => {
                diagnostics.push(SourceDiagnosticIssue {
                    code: SourceDiagnosticIssueCode::RetiredRequirement,
                    message: format!(
                        "Reference to retired rule '{}'",
                        retired_rule
                            .as_ref()
                            .map(RuleId::to_string)
                            .unwrap_or_default()
                    ),
                    line: reference.line,
                    start_line,
                    start_char,
                    end_line,
                    end_char,
                    reference_rule_id: retired_rule.clone(),
                    reference_text: None,
                });
            }
            KnownRuleMatch::Exact => {}
            KnownRuleMatch::Stale(current_rule_id) => {
                let message = stale_diagnostic_message_short(
                    &reference.req_id,
                    ctx.rules_by_id.get(&current_rule_id),
                );
                diagnostics.push(SourceDiagnosticIssue {
                    code: SourceDiagnosticIssueCode::Stale { current_rule_id },
                    message,
                    line: reference.line,
                    start_line,
                    start_char,
                    end_line,
                    end_char,
                    reference_rule_id: Some(reference.req_id.clone()),
                    reference_text: None,
                });
            }
            KnownRuleMatch::Missing => {
                let message = unknown_rule_message_with_context(
                    &reference.prefix,
                    &reference.verb,
                    &reference.req_id,
                    known_for_prefix,
                );
                diagnostics.push(SourceDiagnosticIssue {
                    code: SourceDiagnosticIssueCode::UnknownRequirement,
                    message,
                    line: reference.line,
                    start_line,
                    start_char,
                    end_line,
                    end_char,
                    reference_rule_id: Some(reference.req_id.clone()),
                    reference_text: Some(format!(
                        "{}[{} {}]",
                        reference.prefix, reference.verb, reference.req_id
                    )),
                });
            }
        }

        if is_test && reference.verb == RefVerb::Impl {
            diagnostics.push(SourceDiagnosticIssue {
                code: SourceDiagnosticIssueCode::ImplInTestFile,
                message: "Implementation reference in test file (use 'verify' instead)".to_string(),
                line: reference.line,
                start_line,
                start_char,
                end_line,
                end_char,
                reference_rule_id: Some(reference.req_id.clone()),
                reference_text: None,
            });
        }
    }

    for warning in &reqs.warnings {
        let (start_line, start_char, end_line, end_char) =
            lines.range(warning.span.offset, warning.span.length);
        let message = match &warning.kind {
            tracey_core::WarningKind::UnknownVerb(verb) => {
                format!("Unknown verb: '{}'", verb)
            }
            tracey_core::WarningKind::MalformedReference => "Malformed reference".to_string(),
            tracey_core::WarningKind::UnreadableYaml => format!(
                "The YAML grammar could not read {}, so its comments were not read",
                warning.file.display()
            ),
            tracey_core::WarningKind::UnreadableRequirementId(text) => {
                unreadable_requirement_id_message(text)
            }
        };

        diagnostics.push(SourceDiagnosticIssue {
            code: SourceDiagnosticIssueCode::ParseWarning,
            message,
            line: warning.line,
            start_line,
            start_char,
            end_line,
            end_char,
            reference_rule_id: None,
            reference_text: None,
        });
    }

    diagnostics
}

fn unreadable_requirement_id_message(text: &str) -> String {
    format!("Could not read the requirement ID '{text}'")
}

fn source_issue_to_lsp(issue: SourceDiagnosticIssue) -> LspDiagnostic {
    let (severity, code) = match issue.code {
        SourceDiagnosticIssueCode::UnknownPrefix => ("hint", "unknown-prefix"),
        SourceDiagnosticIssueCode::Stale { .. } => ("warning", "stale"),
        SourceDiagnosticIssueCode::UnknownRequirement => ("warning", "orphaned"),
        SourceDiagnosticIssueCode::RetiredRequirement => ("error", "retired"),
        SourceDiagnosticIssueCode::ImplInTestFile => ("warning", "impl-in-test"),
        SourceDiagnosticIssueCode::ParseWarning => ("warning", "parse-warning"),
    };
    LspDiagnostic {
        severity: severity.to_string(),
        code: code.to_string(),
        message: issue.message,
        start_line: issue.start_line,
        start_char: issue.start_char,
        end_line: issue.end_line,
        end_char: issue.end_char,
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_validation_by_impl(
    abs_root: &Path,
    config_path: &Path,
    forward_by_impl: &BTreeMap<ImplKey, ApiSpecForward>,
    source_files_by_impl: &BTreeMap<ImplKey, BTreeSet<PathBuf>>,
    source_reqs_by_file: &BTreeMap<PathBuf, Reqs>,
    source_issues: &BTreeMap<PathBuf, Vec<SourceDiagnosticIssue>>,
    include_parse_failures_by_impl: &BTreeMap<ImplKey, BTreeMap<PathBuf, String>>,
) -> BTreeMap<ImplKey, ValidationResult> {
    let mut out = BTreeMap::new();

    for (impl_key, forward_data) in forward_by_impl {
        let (spec, impl_name) = impl_key;
        let mut errors = Vec::new();

        let mut seen_ids: HashMap<RuleId, (&Option<String>, Option<usize>)> = HashMap::new();
        let mut seen_bases: HashMap<String, (&RuleId, &Option<String>, Option<usize>)> =
            HashMap::new();

        for rule in &forward_data.rules {
            if let Some((prev_file, prev_line)) = seen_ids.get(&rule.id) {
                errors.push(ValidationError {
                    code: ValidationErrorCode::DuplicateRequirement,
                    message: format!(
                        "Duplicate rule ID '{}' (first defined at {}:{})",
                        rule.id,
                        prev_file.as_deref().unwrap_or("?"),
                        prev_line.unwrap_or(0)
                    ),
                    file: rule.source_file.clone(),
                    line: rule.source_line,
                    column: rule.source_column,
                    related_rules: vec![rule.id.clone()],
                    reference_rule_id: None,
                    reference_text: None,
                });
            } else {
                seen_ids.insert(rule.id.clone(), (&rule.source_file, rule.source_line));
            }

            if let Some((prev_rule_id, prev_file, prev_line)) =
                seen_bases.get(rule.id.base.as_str())
            {
                errors.push(ValidationError {
                    code: ValidationErrorCode::DuplicateRequirement,
                    message: format!(
                        "Duplicate rule base '{}' across versions ('{}' and '{}') in same spec (first defined at {}:{})",
                        rule.id.base,
                        prev_rule_id,
                        rule.id,
                        prev_file.as_deref().unwrap_or("?"),
                        prev_line.unwrap_or(0)
                    ),
                    file: rule.source_file.clone(),
                    line: rule.source_line,
                    column: rule.source_column,
                    related_rules: vec![(*prev_rule_id).clone(), rule.id.clone()],
                    reference_rule_id: None,
                    reference_text: None,
                });
            } else {
                seen_bases.insert(
                    rule.id.base.clone(),
                    (&rule.id, &rule.source_file, rule.source_line),
                );
            }
        }

        for rule in &forward_data.rules {
            if !is_valid_rule_id(&rule.id) {
                errors.push(ValidationError {
                    code: ValidationErrorCode::InvalidNaming,
                    message: format!(
                        "Rule ID '{}' doesn't follow naming convention (use dot-separated segments of letters, digits, hyphens, or underscores)",
                        rule.id
                    ),
                    file: rule.source_file.clone(),
                    line: rule.source_line,
                    column: rule.source_column,
                    related_rules: vec![],
                    reference_rule_id: None,
                    reference_text: None,
                });
            }
        }

        if let Some(source_files) = source_files_by_impl.get(impl_key) {
            for path in source_files {
                let Some(reqs) = source_reqs_by_file.get(path) else {
                    continue;
                };
                for warning in &reqs.warnings {
                    let rel_path = path
                        .strip_prefix(abs_root)
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|_| compute_relative_path(abs_root, path));
                    let (code, message) = match &warning.kind {
                        tracey_core::WarningKind::UnreadableYaml => (
                            ValidationErrorCode::UnreadableYaml,
                            format!(
                                "The YAML grammar could not read {rel_path}, so its comments were not read"
                            ),
                        ),
                        tracey_core::WarningKind::UnreadableRequirementId(text) => (
                            ValidationErrorCode::UnreadableRequirementId,
                            unreadable_requirement_id_message(text),
                        ),
                        tracey_core::WarningKind::UnknownVerb(_)
                        | tracey_core::WarningKind::MalformedReference => continue,
                    };
                    errors.push(ValidationError {
                        code,
                        message,
                        file: Some(rel_path),
                        line: Some(warning.line),
                        column: None,
                        related_rules: Vec::new(),
                        reference_rule_id: None,
                        reference_text: None,
                    });
                }
                if reqs.references.is_empty() {
                    continue;
                }
                let Some(issues) = source_issues.get(path) else {
                    continue;
                };
                let rel_path = path
                    .strip_prefix(abs_root)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| compute_relative_path(abs_root, path));

                for issue in issues.clone() {
                    let (code, related_rules) = match issue.code {
                        SourceDiagnosticIssueCode::UnknownPrefix => {
                            (ValidationErrorCode::UnknownPrefix, Vec::new())
                        }
                        SourceDiagnosticIssueCode::Stale { current_rule_id } => {
                            (ValidationErrorCode::StaleRequirement, vec![current_rule_id])
                        }
                        SourceDiagnosticIssueCode::UnknownRequirement => {
                            (ValidationErrorCode::UnknownRequirement, Vec::new())
                        }
                        SourceDiagnosticIssueCode::RetiredRequirement => (
                            ValidationErrorCode::RetiredRequirement,
                            issue
                                .reference_rule_id
                                .clone()
                                .map_or_else(Vec::new, |id| vec![id]),
                        ),
                        SourceDiagnosticIssueCode::ImplInTestFile => (
                            ValidationErrorCode::ImplInTestFile,
                            issue
                                .reference_rule_id
                                .clone()
                                .map_or_else(Vec::new, |id| vec![id]),
                        ),
                        SourceDiagnosticIssueCode::ParseWarning => continue,
                    };
                    errors.push(ValidationError {
                        code,
                        message: issue.message,
                        file: Some(rel_path.clone()),
                        line: Some(issue.line),
                        column: Some(issue.start_char as usize + 1),
                        related_rules,
                        reference_rule_id: issue.reference_rule_id,
                        reference_text: issue.reference_text,
                    });
                }
            }
        }

        if let Some(parse_failures) = include_parse_failures_by_impl.get(impl_key) {
            let config_rel_path = config_path
                .strip_prefix(abs_root)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| compute_relative_path(abs_root, config_path));
            let supported_file_types = supported_file_types();

            for (path, reason) in parse_failures {
                let rel_path = path
                    .strip_prefix(abs_root)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| compute_relative_path(abs_root, path));
                errors.push(ValidationError {
                    code: ValidationErrorCode::IncludeUnparseableFile,
                    message: format!(
                        "Include discovered '{rel_path}' but Tracey could not parse it ({reason}). Supported file types: {supported_file_types}. To fix this, either move/rename annotations to a supported file type, or update include/exclude patterns so this file is not scanned."
                    ),
                    file: Some(config_rel_path.clone()),
                    line: Some(1),
                    column: Some(1),
                    related_rules: Vec::new(),
                    reference_rule_id: None,
                    reference_text: None,
                });
            }
        }

        for cycle in detect_circular_dependencies(forward_data) {
            errors.push(ValidationError {
                code: ValidationErrorCode::CircularDependency,
                message: format!(
                    "Circular dependency detected: {}",
                    cycle
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(" -> ")
                ),
                file: None,
                line: None,
                column: None,
                related_rules: cycle,
                reference_rule_id: None,
                reference_text: None,
            });
        }

        let warning_count = errors
            .iter()
            .filter(|error| error.code.severity() == ValidationSeverity::Warning)
            .count();
        let error_count = errors.len() - warning_count;
        out.insert(
            impl_key.clone(),
            ValidationResult {
                spec: spec.clone(),
                impl_name: impl_name.clone(),
                errors,
                warning_count,
                error_count,
            },
        );
    }

    out
}

fn source_reference_uses_explicit_verb(
    content: &str,
    offset: usize,
    length: usize,
    prefix: &str,
) -> bool {
    let end = offset.saturating_add(length);
    let Some(span_text) = content.get(offset..end) else {
        return true;
    };
    let Some(inner) = span_text
        .strip_prefix(prefix)
        .and_then(|s| s.strip_prefix('['))
        .and_then(|s| s.strip_suffix(']'))
    else {
        return true;
    };
    inner.contains(' ')
}

#[allow(clippy::too_many_arguments)]
fn compute_workspace_diagnostics(
    abs_root: &Path,
    config_path: &Path,
    config: &ApiConfig,
    forward_by_impl: &BTreeMap<ImplKey, ApiSpecForward>,
    source_reqs_by_file: &BTreeMap<PathBuf, Reqs>,
    spec_diagnostics: &BTreeMap<PathBuf, Arc<SpecDiagnosticSource>>,
    source_issues: &BTreeMap<PathBuf, Vec<SourceDiagnosticIssue>>,
    include_parse_failures: &BTreeMap<PathBuf, String>,
) -> Vec<LspFileDiagnostics> {
    let mut out = Vec::new();

    // Source file diagnostics
    for path in source_reqs_by_file.keys() {
        let Some(issues) = source_issues.get(path) else {
            continue;
        };
        let diagnostics = issues
            .iter()
            .cloned()
            .map(source_issue_to_lsp)
            .collect::<Vec<_>>();

        if diagnostics.is_empty() {
            continue;
        }

        let rel_path = path
            .strip_prefix(abs_root)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| compute_relative_path(abs_root, path));
        out.push(LspFileDiagnostics {
            path: rel_path,
            diagnostics,
        });
    }

    // Spec file diagnostics (coverage hints + cross-reference validation)
    out.extend(compute_spec_file_diagnostics(
        abs_root,
        config,
        forward_by_impl,
        spec_diagnostics,
    ));

    if !include_parse_failures.is_empty() {
        let config_rel_path = config_path
            .strip_prefix(abs_root)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| compute_relative_path(abs_root, config_path));
        let supported_file_types = supported_file_types();

        let diagnostics = include_parse_failures
            .iter()
            .map(|(path, reason)| {
                let rel_path = path
                    .strip_prefix(abs_root)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| compute_relative_path(abs_root, path));
                LspDiagnostic {
                    severity: "warning".to_string(),
                    code: "include-unparseable-file".to_string(),
                    message: format!(
                        "Include discovered '{rel_path}' but Tracey could not parse it ({reason}). Supported file types: {supported_file_types}. To fix this, either move/rename annotations to a supported file type, or update include/exclude patterns so this file is not scanned."
                    ),
                    start_line: 0,
                    start_char: 0,
                    end_line: 0,
                    end_char: 1,
                }
            })
            .collect();

        out.push(LspFileDiagnostics {
            path: config_rel_path,
            diagnostics,
        });
    }

    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Parse an inline code span content like `r[auth.login]` into (prefix, rule_id).
/// Returns None if the content doesn't match the `PREFIX[RULE_ID]` pattern.
pub(crate) fn parse_inline_rule_reference(content: &str) -> Option<(String, RuleId)> {
    let bytes = content.as_bytes();
    let bracket = bytes.iter().position(|&b| b == b'[')?;
    if bracket == 0 {
        return None;
    }
    let prefix = &content[..bracket];
    if !prefix
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return None;
    }
    let rest = &content[bracket + 1..];
    let close = rest.find(']')?;
    if close + bracket + 2 != content.len() {
        return None; // extra chars after ]
    }
    let rule_str = &rest[..close];
    let rule_id = parse_rule_id(rule_str)?;
    Some((prefix.to_string(), rule_id))
}

/// Compute diagnostics for spec markdown files: coverage hints + cross-reference validation.
fn compute_spec_file_diagnostics(
    abs_root: &Path,
    config: &ApiConfig,
    forward_by_impl: &BTreeMap<ImplKey, ApiSpecForward>,
    spec_diagnostics: &BTreeMap<PathBuf, Arc<SpecDiagnosticSource>>,
) -> Vec<LspFileDiagnostics> {
    let mut out = Vec::new();

    let known_prefixes: std::collections::HashSet<&str> =
        config.specs.iter().map(|s| s.prefix.as_str()).collect();
    if known_prefixes.is_empty() {
        return out;
    }

    let mut known_rules_by_prefix: HashMap<&str, HashMap<&str, Vec<&RuleId>>> = HashMap::new();
    let mut rules_by_id: HashMap<&RuleId, &ApiRule> = HashMap::new();
    for spec_cfg in &config.specs {
        let rules_by_base = known_rules_by_prefix
            .entry(spec_cfg.prefix.as_str())
            .or_default();
        for ((spec_name, _), forward_data) in forward_by_impl {
            if spec_name == &spec_cfg.name {
                for rule in &forward_data.rules {
                    rules_by_base
                        .entry(rule.id.base.as_str())
                        .or_default()
                        .push(&rule.id);
                    rules_by_id.entry(&rule.id).or_insert(rule);
                }
            }
        }
    }

    let mut best_rule_by_base: HashMap<&str, &ApiRule> = HashMap::new();
    for forward_data in forward_by_impl.values() {
        for rule in &forward_data.rules {
            match best_rule_by_base.get(rule.id.base.as_str()) {
                Some(current) if current.id.version >= rule.id.version => {}
                _ => {
                    best_rule_by_base.insert(rule.id.base.as_str(), rule);
                }
            }
        }
    }

    let no_rules_by_base = HashMap::new();
    for (path, source) in spec_diagnostics {
        let mut diagnostics = Vec::new();

        for (rule_id, (start_line, start_char, end_line, end_char)) in &source.definitions {
            let (start_line, start_char, end_line, end_char) =
                (*start_line, *start_char, *end_line, *end_char);
            let Some(rule) = best_rule_by_base.get(rule_id.base.as_str()) else {
                continue;
            };
            let impl_count = rule.impl_refs.len();
            let verify_count = rule.verify_refs.len();

            if impl_count == 0 {
                diagnostics.push(LspDiagnostic {
                    severity: "hint".to_string(),
                    code: "uncovered".to_string(),
                    message: "Requirement has no implementations".to_string(),
                    start_line,
                    start_char,
                    end_line,
                    end_char,
                });
            } else if verify_count == 0 {
                diagnostics.push(LspDiagnostic {
                    severity: "hint".to_string(),
                    code: "untested".to_string(),
                    message: format!("Requirement has {impl_count} impl but no verification"),
                    start_line,
                    start_char,
                    end_line,
                    end_char,
                });
            }
        }

        for (prefix, req_id, (start_line, start_char, end_line, end_char)) in &source.references {
            let (start_line, start_char, end_line, end_char) =
                (*start_line, *start_char, *end_line, *end_char);

            if !known_prefixes.contains(prefix.as_str()) {
                diagnostics.push(LspDiagnostic {
                    severity: "error".to_string(),
                    code: "unknown-prefix".to_string(),
                    message: format!("Unknown prefix: '{prefix}'"),
                    start_line,
                    start_char,
                    end_line,
                    end_char,
                });
                continue;
            }

            let known_by_base = known_rules_by_prefix
                .get(prefix.as_str())
                .unwrap_or(&no_rules_by_base);
            let candidates = known_by_base
                .get(req_id.base.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]);

            let mut stale_target: Option<&RuleId> = None;
            let mut exact = false;
            for rule_id in candidates {
                match classify_reference_for_rule(rule_id, req_id) {
                    RuleIdMatch::Exact => {
                        exact = true;
                        break;
                    }
                    RuleIdMatch::Stale => {
                        stale_target = Some(rule_id);
                    }
                    RuleIdMatch::NoMatch => {}
                }
            }

            if exact {
                continue;
            }

            if let Some(current_rule_id) = stale_target {
                let mut message = String::from(STALE_IMPLEMENTATION_MUST_CHANGE_PREFIX);
                if let Some(current_rule) = rules_by_id.get(current_rule_id) {
                    message.push_str(&format!(
                        ". Reference '{}' is stale; current rule is '{}'.",
                        req_id, current_rule.id
                    ));
                } else {
                    message.push_str(". The referenced annotation is stale, but the latest matching rule could not be loaded.");
                }
                diagnostics.push(LspDiagnostic {
                    severity: "warning".to_string(),
                    code: "stale".to_string(),
                    message,
                    start_line,
                    start_char,
                    end_line,
                    end_char,
                });
            } else {
                let known_for_prefix: Vec<RuleId> = known_by_base
                    .values()
                    .flatten()
                    .map(|rule_id| (*rule_id).clone())
                    .collect();
                let suggestions = suggest_similar_rule_ids(req_id, &known_for_prefix, 3);
                let message = if suggestions.is_empty() {
                    format!("Reference to unknown rule '{req_id}'")
                } else {
                    format!(
                        "Reference to unknown rule '{}' (did you mean: {})",
                        req_id,
                        suggestions
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                diagnostics.push(LspDiagnostic {
                    severity: "warning".to_string(),
                    code: "orphaned".to_string(),
                    message,
                    start_line,
                    start_char,
                    end_line,
                    end_char,
                });
            }
        }

        if !diagnostics.is_empty() {
            let rel_path = path
                .strip_prefix(abs_root)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| compute_relative_path(abs_root, path));
            out.push(LspFileDiagnostics {
                path: rel_path,
                diagnostics,
            });
        }
    }

    out
}

fn compute_impl_output(
    abs_root: &Path,
    _spec_name: &str,
    impl_name: String,
    marker_prefix: &str,
    extracted_rules: &[Arc<crate::ExtractedRule>],
    refs: Vec<ReqReference>,
    impl_code_units: BTreeMap<PathBuf, Vec<CodeUnit>>,
) -> ImplComputedOutput {
    let impl_start = Instant::now();
    let forward_start = Instant::now();
    struct IndexedRef {
        verb: RefVerb,
        req_id: RuleId,
        code_ref: ApiCodeRef,
        relative_file: String,
        line: usize,
    }
    let mut indexed_refs: Vec<IndexedRef> = Vec::new();
    let mut refs_by_base: HashMap<String, Vec<usize>> = HashMap::new();
    let mut relative_by_file: HashMap<&Path, String> = HashMap::new();
    for r in &refs {
        if r.prefix != marker_prefix {
            continue;
        }
        let relative_display = relative_by_file
            .entry(r.file.as_path())
            .or_insert_with(|| {
                if let Ok(rel) = r.file.strip_prefix(abs_root) {
                    rel.display().to_string()
                } else {
                    compute_relative_path(abs_root, &r.file)
                }
            })
            .clone();
        let idx = indexed_refs.len();
        indexed_refs.push(IndexedRef {
            verb: r.verb,
            req_id: r.req_id.clone(),
            code_ref: ApiCodeRef {
                file: relative_display.clone(),
                line: r.line,
            },
            relative_file: relative_display,
            line: r.line,
        });
        refs_by_base
            .entry(r.req_id.base.clone())
            .or_default()
            .push(idx);
    }

    let mut api_rules = Vec::new();
    let mut current_verify_refs: HashMap<String, Vec<ApiCodeRef>> = HashMap::new();
    let mut flows: Vec<(usize, &[String])> = Vec::new();
    for extracted in extracted_rules {
        let Some(rule_id) = parse_rule_id(&extracted.def.id.to_string()) else {
            continue;
        };
        let mut impl_refs = Vec::new();
        let mut verify_refs = Vec::new();
        let mut depends_refs = Vec::new();
        let mut stale_refs = Vec::new();

        let candidate_idxs = refs_by_base
            .get(&rule_id.base)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for idx in candidate_idxs {
            let entry = &indexed_refs[*idx];
            match classify_reference_for_rule(&rule_id, &entry.req_id) {
                RuleIdMatch::Exact => match entry.verb {
                    RefVerb::Impl | RefVerb::Define => impl_refs.push(entry.code_ref.clone()),
                    RefVerb::Verify => {
                        verify_refs.push(entry.code_ref.clone());
                        current_verify_refs
                            .entry(rule_id.base.clone())
                            .or_default()
                            .push(entry.code_ref.clone());
                    }
                    RefVerb::Depends | RefVerb::Related => {
                        depends_refs.push(entry.code_ref.clone())
                    }
                },
                RuleIdMatch::Stale => match entry.verb {
                    RefVerb::Impl | RefVerb::Define => {
                        impl_refs.push(entry.code_ref.clone());
                        stale_refs.push(ApiStaleRef {
                            file: entry.relative_file.clone(),
                            line: entry.line,
                            reference_id: entry.req_id.clone(),
                        });
                    }
                    RefVerb::Verify => {
                        verify_refs.push(entry.code_ref.clone());
                        stale_refs.push(ApiStaleRef {
                            file: entry.relative_file.clone(),
                            line: entry.line,
                            reference_id: entry.req_id.clone(),
                        });
                    }
                    RefVerb::Depends | RefVerb::Related => {}
                },
                RuleIdMatch::NoMatch => {}
            }
        }

        api_rules.push(ApiRule {
            id: rule_id,
            raw: extracted.def.raw.clone(),
            html: extracted.def.html.clone(),
            status: extracted
                .def
                .metadata
                .status
                .map(|s| s.as_str().to_string()),
            level: extracted.def.metadata.level.map(|l| l.as_str().to_string()),
            source_file: Some(extracted.source_file.clone()),
            format: extracted.format,
            source_line: Some(extracted.def.line),
            source_column: extracted.column,
            section: extracted.section.clone(),
            section_title: extracted.section_title.clone(),
            impl_refs,
            verify_refs,
            depends_refs,
            is_stale: !stale_refs.is_empty(),
            stale_refs,
        });
        if !extracted.steps.is_empty() {
            flows.push((api_rules.len() - 1, &extracted.steps));
        }
    }
    for (flow_idx, steps) in flows {
        if current_verify_refs.contains_key(&api_rules[flow_idx].id.base)
            || !steps.iter().all(|s| current_verify_refs.contains_key(s))
        {
            continue;
        }
        let through_steps = steps
            .iter()
            .flat_map(|s| current_verify_refs[s].iter().cloned())
            .collect::<Vec<_>>();
        api_rules[flow_idx].verify_refs.extend(through_steps);
    }
    api_rules.sort_by(|a, b| a.id.cmp(&b.id));
    let all_search_rules = extracted_rules
        .iter()
        .map(|extracted| search::RuleEntry {
            id: extracted.def.id.to_string(),
            raw: extracted.def.raw.clone(),
            format: extracted.format,
        })
        .collect::<Vec<_>>();
    let forward_elapsed_ms = forward_start.elapsed().as_millis();

    let reverse_start = Instant::now();
    let mut total_units = 0;
    let mut covered_units = 0;
    let mut file_entries = Vec::new();
    for (path, units) in &impl_code_units {
        let relative_display = if let Ok(rel) = path.strip_prefix(abs_root) {
            rel.display().to_string()
        } else {
            compute_relative_path(abs_root, path)
        };
        let file_total = units.len();
        let file_covered = units.iter().filter(|u| !u.req_refs.is_empty()).count();
        total_units += file_total;
        covered_units += file_covered;
        file_entries.push(ApiFileEntry {
            path: relative_display,
            total_units: file_total,
            covered_units: file_covered,
        });
    }
    file_entries.sort_by(|a, b| a.path.cmp(&b.path));
    let reverse_elapsed_ms = reverse_start.elapsed().as_millis();

    ImplComputedOutput {
        impl_name,
        api_rules,
        all_search_rules,
        code_files: impl_code_units.len(),
        impl_code_units,
        reverse_data: ApiReverseData {
            total_units,
            covered_units,
            files: file_entries,
        },
        refs_len: refs.len(),
        total_units,
        covered_units,
        forward_elapsed_ms,
        reverse_elapsed_ms,
        elapsed_ms: impl_start.elapsed().as_millis(),
    }
}

const EMPTY_SPEC_PREFIX: &str = "r";

// r[impl config.spec.prefix+3]
fn spec_marker_prefix(
    spec_name: &str,
    configured: Option<&str>,
    rules: &[Arc<crate::ExtractedRule>],
) -> Result<String> {
    let unique_prefixes: BTreeSet<&str> = rules.iter().map(|r| r.prefix.as_str()).collect();
    let mut prefixes = unique_prefixes.into_iter();
    match (prefixes.next(), prefixes.next(), configured) {
        (None, _, Some(configured)) => Ok(configured.to_string()),
        (None, _, None) => Ok(EMPTY_SPEC_PREFIX.to_string()),
        (Some(inferred), None, None) => Ok(inferred.to_string()),
        (Some(inferred), None, Some(configured)) if configured == inferred => {
            Ok(inferred.to_string())
        }
        (Some(inferred), None, Some(configured)) => Err(eyre::eyre!(
            "Spec '{}' configures `prefix {}`, but its requirement markers use the prefix `{}`.\n\n\
             Remove the `prefix` field from this spec config, or set it to `{}`.",
            spec_name,
            configured,
            inferred,
            inferred
        )),
        (Some(first), Some(second), _) => {
            let prefixes = [first, second]
                .into_iter()
                .chain(prefixes)
                .collect::<Vec<_>>()
                .join(", ");
            Err(eyre::eyre!(
                "Spec '{}' uses multiple requirement marker prefixes ({}). \
                 Use a single prefix per spec.",
                spec_name,
                prefixes
            ))
        }
    }
}

pub async fn build_dashboard_data(
    project_root: &Path,
    config: &Config,
    version: u64,
    quiet: bool,
) -> Result<DashboardData> {
    let mut cache = BuildCache::default();
    let default_config_path = project_root.join(".config/tracey/config.styx");
    let config_path = if default_config_path.exists() {
        default_config_path
    } else {
        project_root.join("config.styx")
    };
    build_dashboard_data_with_overlay_and_cache(
        project_root,
        &config_path,
        config,
        version,
        quiet,
        &FileOverlay::new(),
        &mut cache,
        &[],
    )
    .await
}

pub async fn build_dashboard_data_with_overlay(
    project_root: &Path,
    config: &Config,
    version: u64,
    quiet: bool,
    overlay: &FileOverlay,
) -> Result<DashboardData> {
    let mut cache = BuildCache::default();
    let default_config_path = project_root.join(".config/tracey/config.styx");
    let config_path = if default_config_path.exists() {
        default_config_path
    } else {
        project_root.join("config.styx")
    };
    build_dashboard_data_with_overlay_and_cache(
        project_root,
        &config_path,
        config,
        version,
        quiet,
        overlay,
        &mut cache,
        &[],
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn build_dashboard_data_with_overlay_and_cache(
    project_root: &Path,
    config_path: &Path,
    config: &Config,
    version: u64,
    quiet: bool,
    overlay: &FileOverlay,
    cache: &mut BuildCache,
    changed_files: &[PathBuf],
) -> Result<DashboardData> {
    let build_start = Instant::now();
    let abs_root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let mut cache_stats = CacheStats::default();
    let mut walk_memo = WalkMemo::default();

    let mut api_config = ApiConfig {
        project_root: abs_root.display().to_string(),
        specs: Vec::new(),
    };

    let mut forward_by_impl: BTreeMap<ImplKey, ApiSpecForward> = BTreeMap::new();
    let mut reverse_by_impl: BTreeMap<ImplKey, ApiReverseData> = BTreeMap::new();
    let mut code_units_by_impl: BTreeMap<ImplKey, BTreeMap<PathBuf, Vec<CodeUnit>>> =
        BTreeMap::new();
    let specs_content_by_impl: BTreeMap<ImplKey, ApiSpecData> = BTreeMap::new();
    let mut spec_includes_by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut format_config_by_spec: BTreeMap<String, FormatConfig> = BTreeMap::new();
    let mut all_file_contents: BTreeMap<PathBuf, Arc<str>> = BTreeMap::new();
    let mut all_spec_diagnostics: BTreeMap<PathBuf, Arc<SpecDiagnosticSource>> = BTreeMap::new();
    let mut all_source_reqs_by_file: BTreeMap<PathBuf, Reqs> = BTreeMap::new();
    let mut source_files_by_impl: BTreeMap<ImplKey, BTreeSet<PathBuf>> = BTreeMap::new();
    let mut all_search_rules: Vec<search::RuleEntry> = Vec::new();
    let mut total_extracted_rules = 0usize;
    let mut total_source_refs = 0usize;
    let mut total_code_files = 0usize;
    let mut total_code_units = 0usize;
    let mut include_parse_failures: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut include_parse_failures_by_impl: BTreeMap<ImplKey, BTreeMap<PathBuf, String>> =
        BTreeMap::new();
    let total_impls: usize = config.specs.iter().map(|s| s.impls.len()).sum();

    info!(
        "dashboard build start version={} specs={} impls={} overlay_files={}",
        version,
        config.specs.len(),
        total_impls,
        overlay.len()
    );

    let mut prefetch_roots: Vec<(PathBuf, bool)> = Vec::new();
    let mut add_roots = |include: &[String]| {
        prefetch_roots.extend(
            resolve_scan_roots(project_root, include)
                .into_iter()
                .flatten()
                .map(|spec| (spec.root, spec.exact_file)),
        );
    };
    for spec_config in &config.specs {
        if changed_files.is_empty() {
            add_roots(&spec_config.include);
        }
        for impl_config in &spec_config.impls {
            if changed_files.is_empty() {
                add_roots(&impl_config.include);
            }
            if !impl_config.test_include.is_empty() {
                add_roots(&impl_config.test_include);
            }
        }
    }
    walk_memo.prefetch(&prefetch_roots);

    // r[impl config.impl.test_include]
    // Collect all test file patterns and find matching files
    let test_files_start = Instant::now();
    let mut test_files: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for spec_config in &config.specs {
        for impl_config in &spec_config.impls {
            if impl_config.test_include.is_empty() {
                continue;
            }
            // Same root/exclude handling as the file scan itself, so an
            // excluded file is never treated as a test file.
            // r[impl config.impl.exclude]
            let (roots, _) = build_scan_roots(project_root, &impl_config.test_include);
            let matchers = compile_excludes(&impl_config.exclude);
            for root_pattern in &roots {
                for file in walk_memo.files(root_pattern).iter() {
                    let path = file.path.as_path();
                    if path_matches_root_pattern(path, root_pattern)
                        && exclude_match(path, &roots, &matchers).is_none()
                    {
                        test_files.insert(file.path.clone());
                    }
                }
            }
        }
    }
    info!(
        "dashboard build test file scan done test_files={} elapsed_ms={}",
        test_files.len(),
        test_files_start.elapsed().as_millis()
    );

    for spec_config in &config.specs {
        let spec_start = Instant::now();
        let spec_name = &spec_config.name;
        let include_patterns: Vec<String> = spec_config.include.to_vec();

        // Validate that spec has at least one implementation
        if spec_config.impls.is_empty() {
            return Err(eyre::eyre!(
                "Spec '{}' has no implementations defined.\n\n\
                Add at least one impl block to your config:\n\n\
                spec {{\n    \
                    name \"{}\"\n    \
                    include \"docs/spec/**/*.{{md,typ}}\"\n\n    \
                    impl {{\n        \
                        name \"main\"\n        \
                        include \"src/**/*.rs\"\n    \
                    }}\n\
                }}",
                spec_name,
                spec_name
            ));
        }

        // Extract requirements directly from markdown files (shared across impls)
        if !quiet {
            eprintln!(
                "   {} requirements from {:?}",
                "Extracting".green(),
                include_patterns
            );
        }
        let LoadedSpecRules {
            rules: extracted_rules,
            paths: spec_file_paths,
            diagnostics: spec_diagnostics,
            did_full_walk: spec_walk_full_scan,
        } = load_rules_from_includes_cached(
            project_root,
            &include_patterns,
            overlay,
            cache,
            quiet,
            changed_files,
            &mut cache_stats,
            &mut walk_memo,
        )
        .await?;
        total_extracted_rules += extracted_rules.len();

        for (spec_path, diagnostics) in spec_diagnostics {
            all_spec_diagnostics.entry(spec_path).or_insert(diagnostics);
        }

        let marker_prefix = spec_marker_prefix(
            spec_name,
            spec_config.prefix.as_deref(),
            &extracted_rules,
        )?;
        info!(
            "dashboard build spec extracted spec={} rules={} marker_prefix={} includes={} walk_full_scan={} elapsed_ms={}",
            spec_name,
            extracted_rules.len(),
            marker_prefix,
            include_patterns.len(),
            spec_walk_full_scan,
            spec_start.elapsed().as_millis()
        );

        api_config.specs.push(ApiSpecInfo {
            name: spec_name.clone(),
            prefix: marker_prefix.clone(),
            source: Some(include_patterns.join(", ")),
            source_url: spec_config.source_url.clone(),
            implementations: spec_config.impls.iter().map(|i| i.name.clone()).collect(),
            // From the matched files rather than the extracted rules, so a
            // spec file that yields no rules still counts.
            formats: spec_file_paths
                .iter()
                .filter_map(|p| SpecFormat::from_path(p))
                .fold(Vec::new(), |mut formats, f| {
                    if !formats.contains(&f) {
                        formats.push(f);
                    }
                    formats
                }),
        });
        spec_includes_by_name.insert(spec_name.clone(), include_patterns.clone());
        format_config_by_spec.insert(spec_name.clone(), spec_config.format.clone());

        // Build data for each implementation
        struct ImplComputeTaskMeta {
            impl_key: ImplKey,
            impl_name: String,
            warning_count: usize,
            scan_elapsed_ms: u128,
            impl_walk_full_scan: bool,
        }
        let mut impl_compute_tasks = Vec::new();
        let mut impl_compute_meta = Vec::new();

        for impl_config in &spec_config.impls {
            let scan_start = Instant::now();
            let impl_name = impl_config.name.clone();
            if !quiet {
                eprintln!("   {} {} implementation", "Scanning".green(), impl_name);
            }
            let include: Vec<String> = if impl_config.include.is_empty() {
                vec!["**/*.rs".to_string()]
            } else {
                impl_config.include.to_vec()
            };
            let exclude: Vec<String> = impl_config.exclude.to_vec();
            let impl_key: ImplKey = (spec_name.clone(), impl_name.clone());
            let (
                mut refs,
                mut parse_warnings,
                parse_failures,
                scan_warnings,
                mut impl_code_units,
                mut impl_file_contents,
                mut impl_source_reqs_by_file,
                mut impl_walk_full_scan,
            ) = scan_impl_files(
                project_root,
                &include,
                &exclude,
                overlay,
                cache,
                changed_files,
                &mut cache_stats,
                &mut walk_memo,
            )
            .await;
            for (path, reason) in parse_failures {
                include_parse_failures
                    .entry(path.clone())
                    .or_insert_with(|| reason.clone());
                include_parse_failures_by_impl
                    .entry(impl_key.clone())
                    .or_default()
                    .entry(path)
                    .or_insert(reason);
            }

            // r[impl config.impl.test_include.extraction]
            if !impl_config.test_include.is_empty() {
                let test_include: Vec<String> = impl_config.test_include.to_vec();
                let (
                    test_refs,
                    test_parse_warnings,
                    test_parse_failures,
                    test_scan_warnings,
                    test_code_units,
                    test_file_contents,
                    test_source_reqs_by_file,
                    test_walk_full_scan,
                ) = scan_impl_files(
                    project_root,
                    &test_include,
                    &exclude,
                    overlay,
                    cache,
                    changed_files,
                    &mut cache_stats,
                    &mut walk_memo,
                )
                .await;
                refs.extend(test_refs);
                parse_warnings.extend(test_parse_warnings);
                for (path, reason) in test_parse_failures {
                    include_parse_failures
                        .entry(path.clone())
                        .or_insert_with(|| reason.clone());
                    include_parse_failures_by_impl
                        .entry(impl_key.clone())
                        .or_default()
                        .entry(path)
                        .or_insert(reason);
                }
                for w in test_scan_warnings {
                    if !quiet {
                        eprintln!("{}", w.yellow());
                    }
                }
                impl_code_units.extend(test_code_units);
                impl_file_contents.extend(test_file_contents);
                for (path, reqs) in test_source_reqs_by_file {
                    impl_source_reqs_by_file.entry(path).or_insert(reqs);
                }
                impl_walk_full_scan = impl_walk_full_scan || test_walk_full_scan;
            }

            let warning_count = scan_warnings.len();
            let scan_elapsed_ms = scan_start.elapsed().as_millis();

            for warning in &scan_warnings {
                if !quiet {
                    eprintln!("{}", warning.yellow());
                }
            }
            total_source_refs += refs.len();
            for (path, content) in impl_file_contents {
                all_file_contents.insert(path, content);
            }
            source_files_by_impl.insert(
                impl_key.clone(),
                impl_source_reqs_by_file.keys().cloned().collect(),
            );
            for (path, reqs) in impl_source_reqs_by_file {
                all_source_reqs_by_file.entry(path).or_insert(reqs);
            }
            if !parse_warnings.is_empty() {
                info!(
                    "dashboard build impl parse warnings spec={} impl={} count={}",
                    spec_name,
                    impl_name,
                    parse_warnings.len()
                );
            }

            let abs_root_cloned = abs_root.clone();
            let spec_name_cloned = spec_name.clone();
            let marker_prefix_cloned = marker_prefix.clone();
            let extracted_rules_cloned = extracted_rules.clone();
            let impl_name_cloned = impl_name.clone();
            impl_compute_tasks.push(tokio::task::spawn_blocking(move || {
                compute_impl_output(
                    &abs_root_cloned,
                    &spec_name_cloned,
                    impl_name_cloned,
                    &marker_prefix_cloned,
                    &extracted_rules_cloned,
                    refs,
                    impl_code_units,
                )
            }));
            impl_compute_meta.push(ImplComputeTaskMeta {
                impl_key,
                impl_name,
                warning_count,
                scan_elapsed_ms,
                impl_walk_full_scan,
            });
        }

        for (task, meta) in impl_compute_tasks.into_iter().zip(impl_compute_meta) {
            let out = task
                .await
                .map_err(|err| eyre::eyre!("Implementation compute task failed: {err}"))?;
            total_code_files += out.code_files;
            total_code_units += out.total_units;
            all_search_rules.extend(out.all_search_rules);

            info!(
                "dashboard build impl processed spec={} impl={} refs={} warnings={} code_files={} code_units={} covered_units={} elapsed_ms={}",
                spec_name,
                out.impl_name,
                out.refs_len,
                meta.warning_count,
                out.code_files,
                out.total_units,
                out.covered_units,
                out.elapsed_ms
            );
            info!(
                "dashboard build impl cache spec={} impl={} walk_full_scan={} files_scanned={}",
                spec_name, out.impl_name, meta.impl_walk_full_scan, out.code_files
            );
            info!(
                "dashboard build impl phases spec={} impl={} scan_ms={} forward_ms={} reverse_ms={} render_ms=0",
                spec_name,
                out.impl_name,
                meta.scan_elapsed_ms,
                out.forward_elapsed_ms,
                out.reverse_elapsed_ms
            );

            forward_by_impl.insert(
                meta.impl_key.clone(),
                ApiSpecForward {
                    name: spec_name.clone(),
                    rules: out.api_rules,
                },
            );
            reverse_by_impl.insert(meta.impl_key.clone(), out.reverse_data);
            code_units_by_impl.insert(meta.impl_key, out.impl_code_units);
        }
        info!(
            "dashboard build spec done spec={} impls={} elapsed_ms={}",
            spec_name,
            spec_config.impls.len(),
            spec_start.elapsed().as_millis()
        );
    }

    // Deduplicate search rules by ID
    all_search_rules.sort_by(|a, b| a.id.cmp(&b.id));
    all_search_rules.dedup_by(|a, b| a.id == b.id);

    // Build search index with all sources and rules
    info!(
        "dashboard build search index deferred files={} rules={}",
        all_file_contents.len(),
        all_search_rules.len()
    );

    let elapsed = build_start.elapsed();
    info!(
        "dashboard build done version={} specs={} impls={} rules={} refs={} code_files={} code_units={} cache_metadata_hits={} cache_hash_hits={} cache_misses={} reparsed_files={} cache_entries={} elapsed_ms={}",
        version,
        api_config.specs.len(),
        forward_by_impl.len(),
        total_extracted_rules,
        total_source_refs,
        total_code_files,
        total_code_units,
        cache_stats.metadata_hits,
        cache_stats.hash_hits,
        cache_stats.misses,
        cache_stats.reparsed,
        cache.source_files.len(),
        elapsed.as_millis()
    );

    Ok(DashboardData {
        config: api_config,
        forward_by_impl,
        reverse_by_impl,
        code_units_by_impl,
        specs_content_by_impl,
        spec_includes_by_name,
        format_config_by_spec,
        search_files: all_file_contents,
        source_reqs_by_file: all_source_reqs_by_file,
        search_rules: all_search_rules,
        diagnostic_inputs: DiagnosticInputs {
            abs_root,
            config_path: config_path.to_path_buf(),
            spec_diagnostics: all_spec_diagnostics,
            source_files_by_impl,
            include_parse_failures,
            include_parse_failures_by_impl,
        },
        diagnostics: std::sync::OnceLock::new(),
        version,
        delta: crate::server::Delta::default(),
        test_files,
    })
}

fn simple_hash(s: &str) -> u64 {
    const K0: u64 = 0xa076_1d64_78bd_642f;
    const K1: u64 = 0xe703_7ed1_a0b4_28db;
    fn fold(a: u64, b: u64) -> u64 {
        let product = (a as u128).wrapping_mul(b as u128);
        (product as u64) ^ ((product >> 64) as u64)
    }
    let bytes = s.as_bytes();
    let mut hash = K0 ^ (bytes.len() as u64);
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_le_bytes(chunk.try_into().expect("chunk of eight bytes"));
        hash = fold(hash ^ word, K1);
    }
    let rest = chunks.remainder();
    if !rest.is_empty() {
        let mut word = [0u8; 8];
        word[..rest.len()].copy_from_slice(rest);
        hash = fold(hash ^ u64::from_le_bytes(word), K1);
    }
    fold(hash, K0)
}

/// Convert the per-spec [`FormatConfig`] schema into the type-erased
/// [`tracey_core::SpecConfigs`] used by `render_spec_html`.
///
/// `facet-styx` is string→struct only (no raw subtree value type), so this
/// is the irreducible per-format coupling: each backend with config gets one
/// arm here translating its `tracey_config` schema (string paths, relative)
/// into its `tracey_core::*Config` (resolved `PathBuf`). Backends with
/// `NoConfig` need no arm — `SpecConfigs::default()` already covers them.
pub fn build_spec_configs(format: &FormatConfig, root: &Path) -> tracey_core::SpecConfigs {
    let mut cfgs = tracey_core::SpecConfigs::default();
    cfgs.insert::<tracey_core::spec::typst::Typst>(tracey_core::TypstConfig {
        package_path: format.typst.package_path.as_ref().map(|p| root.join(p)),
    });
    cfgs
}

#[allow(clippy::too_many_arguments)]
async fn load_spec_content(
    root: &Path,
    patterns: &[&str],
    spec_name: &str,
    impl_name: &str,
    format: &FormatConfig,
    coverage: &BTreeMap<String, RuleCoverage>,
    specs_content: &mut BTreeMap<String, ApiSpecData>,
    overlay: &FileOverlay,
    spec_file_deps: &mut std::collections::HashSet<PathBuf>,
) -> Result<()> {
    // The diagram / code-block handler chain is constant and now lives in the
    // markdown backend; only the inline-code handler depends on caller data
    // (spec/impl names for cross-spec link URLs).
    let inline_code: marq::BoxedInlineCodeHandler = Arc::new(TraceyInlineCodeHandler::new(
        spec_name.to_string(),
        impl_name.to_string(),
    ));

    // Coverage-badge callback shared by every backend. `'static` because the
    // markdown backend boxes it into a `marq::ReqHandler`.
    let badge_for: tracey_core::BadgeFn = {
        let coverage = coverage.clone();
        let spec_name = spec_name.to_string();
        let impl_name = impl_name.to_string();
        Arc::new(move |def: &ReqDefinition, source_file: &str| {
            let cov = coverage.get(&def.id.to_string());
            rule_coverage_badge_html(def, cov, source_file, &spec_name, &impl_name)
        })
    };

    let spec_cfgs = build_spec_configs(format, root);

    // Collect all matching files with their content, weight, and format
    let mut files: Vec<(String, String, i32, SpecFormat)> = Vec::new();

    for entry in project_walker(root).build().flatten() {
        let path = entry.path();

        let Some(fmt) = SpecFormat::from_path(path) else {
            continue;
        };

        let relative = path.strip_prefix(root).unwrap_or(path);

        // Check if path matches any of the patterns
        let matches_any = patterns.iter().any(|p| {
            globset::Glob::new(p)
                .map(|g| g.compile_matcher().is_match(relative))
                .unwrap_or(false)
        });
        if !matches_any {
            continue;
        }

        if let Ok(content) = read_file_with_overlay(path, overlay).await {
            // Parse frontmatter / metadata to get weight
            let weight = parse_weight(fmt, &content);
            files.push((relative.to_string_lossy().to_string(), content, weight, fmt));
        }
    }

    // Sort by weight first, then lexicographically by path for deterministic order.
    files.sort_by(|(path_a, _, weight_a, _), (path_b, _, weight_b, _)| {
        weight_a.cmp(weight_b).then_with(|| path_a.cmp(path_b))
    });

    // Partition the sorted file list into runs of consecutive same-format files
    // and render each run with the appropriate backend.
    //
    // Markdown runs are concatenated and rendered once via marq so that the
    // heading-slug stack and hierarchical IDs span the whole run (matching the
    // pre-multi-format behaviour). Typst files are rendered individually.
    //
    // A single `SlugAllocator` is threaded through every run so heading anchors
    // are unique across the whole spec, with the rendered HTML and the outline
    // always agreeing on the final slug.
    let mut sections: Vec<SpecSection> = Vec::new();
    let mut all_elements: Vec<marq::DocElement> = Vec::new();
    let mut head_injections: Vec<String> = Vec::new();
    let mut slug_alloc = SlugAllocator::default();
    // First render error is held until every run has had a chance to write
    // into `spec_file_deps`; bailing early would leave later runs' helpers
    // unwatched, so fixing them would not trigger a rebuild.
    let mut first_err: Option<eyre::Report> = None;

    for run in files.chunk_by(|a, b| a.3 == b.3) {
        let run_fmt = run[0].3;

        let sources: Vec<tracey_core::RenderSource<'_>> = run
            .iter()
            .map(|(path, content, _, _)| tracey_core::RenderSource {
                path: Path::new(path),
                content,
            })
            .collect();

        let out = match tracey_core::render_spec_html(
            run_fmt,
            tracey_core::RenderInput {
                sources: &sources,
                root,
                badge_for: badge_for.clone(),
                slugs: &mut slug_alloc,
                deps: spec_file_deps,
                inline_code: Some(inline_code.clone()),
            },
            &spec_cfgs,
        )
        .await
        {
            Ok(out) => out,
            Err(e) => {
                first_err.get_or_insert(e);
                continue;
            }
        };

        for sec in out.sections {
            let (source_file, _, weight, _) = &run[sec.source_idx];
            sections.push(SpecSection {
                source_file: source_file.clone(),
                html: sec.html,
                weight: *weight,
            });
            all_elements.extend(sec.elements);
            head_injections.extend(sec.head_injections);
        }
    }

    if let Some(e) = first_err {
        return Err(e);
    }

    // head_injections from multiple runs may repeat (e.g. mermaid loader); the
    // frontend already keys by content hash but dedup here too to keep payload
    // small. Order-preserving so a single-run markdown spec is byte-identical
    // to the pre-refactor output.
    {
        let mut seen = std::collections::HashSet::<u64>::new();
        head_injections.retain(|h| seen.insert(simple_hash(h)));
    }

    // Build outline from elements
    let outline = build_outline(&all_elements, coverage);

    if !sections.is_empty() {
        specs_content.insert(
            spec_name.to_string(),
            ApiSpecData {
                name: spec_name.to_string(),
                sections,
                outline,
                head_injections,
            },
        );
    }

    Ok(())
}

/// Render the spec HTML for a single (spec, impl) pair on demand.
///
/// `deps` receives the project-relative path of every file the typst compiler
/// read while resolving `#import` / `#include`. The caller (the daemon)
/// records these so edits to a transitively-included helper trigger a rebuild
/// even when the helper does not match any spec `include` glob. It is an
/// out-param (not part of the return value) so deps reach the caller even
/// when compilation fails — fixing a syntax error in a helper must trigger a
/// rebuild. Markdown specs and the `typst-spec`-disabled fallback leave it
/// untouched.
pub async fn render_spec_content_for_impl(
    project_root: &Path,
    include_patterns: &[String],
    spec_name: &str,
    impl_name: &str,
    format: &FormatConfig,
    forward: &ApiSpecForward,
    deps: &mut std::collections::HashSet<PathBuf>,
) -> Result<ApiSpecData> {
    let mut coverage: BTreeMap<String, RuleCoverage> = BTreeMap::new();
    for rule in &forward.rules {
        let rule_id_string = rule.id.to_string();
        let has_impl = !rule.impl_refs.is_empty();
        let has_verify = !rule.verify_refs.is_empty();
        let has_stale = rule.is_stale;
        let status = if has_stale {
            "stale"
        } else if has_impl && has_verify {
            "covered"
        } else if has_impl || has_verify {
            "partial"
        } else {
            "uncovered"
        };
        coverage.insert(
            rule_id_string,
            RuleCoverage {
                status,
                impl_refs: rule.impl_refs.clone(),
                verify_refs: rule.verify_refs.clone(),
            },
        );
    }

    let include_pattern_refs: Vec<&str> = include_patterns.iter().map(|s| s.as_str()).collect();
    let mut map = BTreeMap::new();
    let mut abs_deps = std::collections::HashSet::new();
    let load_result = load_spec_content(
        project_root,
        &include_pattern_refs,
        spec_name,
        impl_name,
        format,
        &coverage,
        &mut map,
        &FileOverlay::new(),
        &mut abs_deps,
    )
    .await;
    // Relativize deps into the out-param BEFORE propagating any error: a
    // helper that broke the compile is exactly the file the watcher needs to
    // know about. The watcher filter compares project-relative paths; paths
    // that don't live under the project root (shouldn't happen for
    // non-package imports, which resolve under the spec file's directory) are
    // dropped.
    let canon_root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    deps.extend(abs_deps.into_iter().filter_map(|p| {
        p.strip_prefix(project_root)
            .or_else(|_| p.strip_prefix(&canon_root))
            .ok()
            .map(Path::to_path_buf)
    }));
    load_result?;
    map.remove(spec_name)
        .ok_or_else(|| eyre::eyre!("Spec content not found for {spec_name}/{impl_name}"))
}

/// Build an outline with coverage info from document elements.
/// Returns a flat list of outline entries with both direct and aggregated coverage.
fn build_outline(
    elements: &[marq::DocElement],
    coverage: &BTreeMap<String, RuleCoverage>,
) -> Vec<OutlineEntry> {
    use marq::DocElement;

    // First pass: collect headings with their direct rule coverage
    let mut entries: Vec<OutlineEntry> = Vec::new();
    let mut current_heading_idx: Option<usize> = None;

    for element in elements {
        match element {
            DocElement::Heading(h) => {
                entries.push(OutlineEntry {
                    title: h.title.clone(),
                    slug: h.id.clone(),
                    level: h.level,
                    coverage: OutlineCoverage::default(),
                    aggregated: OutlineCoverage::default(),
                });
                current_heading_idx = Some(entries.len() - 1);
            }
            DocElement::Req(r) => {
                if let Some(idx) = current_heading_idx {
                    let cov = coverage.get(&r.id.to_string());
                    let has_impl = cov.is_some_and(|c| !c.impl_refs.is_empty());
                    let has_verify = cov.is_some_and(|c| !c.verify_refs.is_empty());

                    entries[idx].coverage.total += 1;
                    if has_impl {
                        entries[idx].coverage.impl_count += 1;
                    }
                    if has_verify {
                        entries[idx].coverage.verify_count += 1;
                    }
                }
            }
            DocElement::Paragraph(_) => {
                // Paragraphs don't contribute to outline coverage
            }
        }
    }

    // Second pass: aggregate coverage up the hierarchy
    // For each heading, its aggregated coverage includes:
    // - Its own direct coverage
    // - All coverage from headings with higher level numbers (deeper nesting) that follow it
    //   until we hit a heading with the same or lower level number

    // Start with direct coverage as the base for aggregated
    for entry in &mut entries {
        entry.aggregated = entry.coverage.clone();
    }

    // Process in reverse order to propagate child coverage up to parents
    for i in (0..entries.len()).rev() {
        let current_level = entries[i].level;

        // Look forward to find all children (headings with higher level until we hit same/lower level)
        let mut j = i + 1;
        while j < entries.len() && entries[j].level > current_level {
            // Only aggregate immediate children (next level down)
            // Children already have their subtree aggregated from the reverse pass
            if entries[j].level == current_level + 1 {
                let child_agg = entries[j].aggregated.clone();
                entries[i].aggregated.total += child_agg.total;
                entries[i].aggregated.impl_count += child_agg.impl_count;
                entries[i].aggregated.verify_count += child_agg.verify_count;
            }
            j += 1;
        }
    }

    entries
}

#[cfg(test)]
mod glob_tests {
    use super::*;

    #[test]
    fn split_glob_prefix_stops_at_whole_components() {
        assert_eq!(split_glob_prefix("crates/**/*.rs"), ("crates", "**/*.rs"));
        assert_eq!(
            split_glob_prefix("tests/parse_*.rs"),
            ("tests", "parse_*.rs")
        );
        assert_eq!(split_glob_prefix("src/[!f]*.rs"), ("src", "[!f]*.rs"));
        assert_eq!(split_glob_prefix("docs/{a,b}/*.md"), ("docs", "{a,b}/*.md"));
        assert_eq!(split_glob_prefix("**/*.rs"), ("", "**/*.rs"));
        assert_eq!(split_glob_prefix("*.md"), ("", "*.md"));
        assert_eq!(split_glob_prefix("../marq/**/*.rs"), ("../marq", "**/*.rs"));
        assert_eq!(split_glob_prefix("spec.md"), ("spec.md", ""));
    }

    #[test]
    fn excludes_match_project_relative_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("crates/foo/tests/fixtures")).unwrap();
        let (roots, warnings) = build_scan_roots(root, &["crates/**/*.rs".to_string()]);
        assert!(warnings.is_empty(), "{warnings:?}");
        let fixture = root.join("crates/foo/tests/fixtures/x.rs");
        let source = root.join("crates/foo/src/lib.rs");

        let exclude = ["crates/foo/tests/fixtures/**".to_string()];
        assert!(path_matches_excludes(&fixture, &roots, &exclude));
        assert!(!path_matches_excludes(&source, &roots, &exclude));

        assert_eq!(
            exclude_match(&fixture, &roots, &compile_excludes(&exclude)),
            Some(ExcludeMatch::ProjectRelative)
        );

        // Patterns relative to the scan root keep working, but are flagged
        // as deprecated.
        let legacy = ["foo/tests/fixtures/**".to_string()];
        assert!(path_matches_excludes(&fixture, &roots, &legacy));
        assert_eq!(
            exclude_match(&fixture, &roots, &compile_excludes(&legacy)),
            Some(ExcludeMatch::Legacy {
                pattern: "foo/tests/fixtures/**".to_string(),
                base: PathBuf::from("crates"),
            })
        );
    }

    // r[verify config.impl.include.unreadable-type-warning]
    // r[verify ref.parser.hash-files]
    #[tokio::test]
    async fn scan_reads_hash_files_and_warns_of_unreadable_types() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("deploy")).unwrap();
        let mark = "# r[impl delivery.deploy.non-root+1]\n";
        for name in ["Dockerfile", "Containerfile.dev", "security-headers.conf"] {
            std::fs::write(root.join("deploy").join(name), mark).unwrap();
        }
        std::fs::write(root.join("deploy/notes.xyz"), mark).unwrap();
        std::fs::write(root.join("deploy/LICENSE"), "text\n").unwrap();

        let (refs, _, failures, warnings, ..) = scan_impl_files(
            root,
            &["deploy/*".to_string()],
            &[],
            &FileOverlay::new(),
            &mut BuildCache::default(),
            &[],
            &mut CacheStats::default(),
            &mut WalkMemo::default(),
        )
        .await;

        let mut read: Vec<_> = refs
            .iter()
            .map(|r| r.file.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        read.sort();
        assert_eq!(
            read,
            ["Containerfile.dev", "Dockerfile", "security-headers.conf"]
        );
        let mut warnings = warnings;
        warnings.sort();
        assert_eq!(
            warnings,
            [
                "Warning: 'deploy/LICENSE' matches an include or test_include pattern, but the tracer cannot read marks in files of that type (no extension)",
                "Warning: 'deploy/notes.xyz' matches an include or test_include pattern, but the tracer cannot read marks in files of that type (extension '.xyz')",
            ]
        );
        assert_eq!(failures.len(), 2, "{failures:?}");
    }

    #[test]
    fn full_walk_warns_about_legacy_excludes_once() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let fixtures = root.join("crates/foo/tests/fixtures");
        std::fs::create_dir_all(&fixtures).unwrap();
        std::fs::write(fixtures.join("a.rs"), "").unwrap();
        std::fs::write(fixtures.join("b.rs"), "").unwrap();
        std::fs::create_dir_all(root.join("crates/foo/src")).unwrap();
        std::fs::write(root.join("crates/foo/src/lib.rs"), "").unwrap();
        let (roots, _) = build_scan_roots(root, &["crates/**/*.rs".to_string()]);

        let legacy = ["foo/tests/fixtures/**".to_string()];
        let (files, warnings) =
            full_walk_for_roots(&roots, false, false, &legacy, &mut WalkMemo::default());
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("crates/foo/tests/fixtures/**"),
            "{}",
            warnings[0]
        );

        let modern = ["crates/foo/tests/fixtures/**".to_string()];
        let (files, warnings) =
            full_walk_for_roots(&roots, false, false, &modern, &mut WalkMemo::default());
        assert_eq!(files.len(), 1, "{files:?}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }
}
