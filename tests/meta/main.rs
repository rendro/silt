//! Test suite: documentation, parity and source-text checks.
//!
//! One test binary; each module was a separate test crate before.

mod builtin_docs_frontmatter_tests;
mod cargo_fuzz_pin_tests;
mod checker_texts_name_builtins_as_the_file_does_tests;
mod docs_error_text_lines_tests;
mod docs_false_claims_tests;
mod docs_frontmatter_parity_tests;
mod docs_markdown_println_parity_tests;
mod docs_module_placeholder_not_stdlib_tests;
mod docs_no_builtin_trait_redeclared_tests;
mod docs_primitive_descriptor_list_tests;
mod docs_readme_tooling_and_postgres_tests;
mod docs_site_tests;
mod docs_stdlib_index_tests;
mod docs_supervisor_snippet_runs_tests;
mod docs_top_level_order_tests;
mod editor_grammar_comments_and_braces_tests;
mod editor_grammar_names_tests;
mod editor_grammar_number_literals_tests;
mod editor_grammar_string_escapes_tests;
mod editor_grammars_cover_lexer_operators_tests;
mod editor_grammars_operator_parity_tests;
#[path = "../support/env_switch.rs"]
mod env_switch;
mod error_codes_page_tests;
mod features_footer_cargo_parity_tests;
mod fmt_check_message_tests;
mod fuzz_target_wiring_tests;
mod keyword_list_parity_tests;
mod lexer_keyword_parity_tests;
mod normalize_path_one_definition_tests;
mod public_api_tests;
mod readme_keyword_parity_tests;
mod release_asset_name_parity_tests;
mod release_version_drift_tests;
mod repl_completion_of_pattern_binders_tests;
mod rustdoc_warnings_lock_tests;
mod scheduled_run_failure_tests;
mod side_crate_lock_tests;
mod stdlib_reference_tests;
mod tcp_tls_stream_wrapper_tests;
mod unsafe_code_tool_runs_tests;
mod vscode_metadata_and_primitive_partition_tests;
