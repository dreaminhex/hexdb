"""Verify that selected Rust tests actually report success on the Linux x64 lane."""
from pathlib import Path
import sys

REQUIRED = (
    "client::tests::fly_proxy_header_is_parsed_as_the_original_client",
    "crypt::tests::key_ring_encrypts_rotates_and_binds_aad",
    "totp_and_backup_codes_guard_sign_in",
    "a_one_time_code_signs_in_once_across_the_lattice",
    "sessions_end_on_sign_out_password_change_lock_and_role_loss",
    "row_filters_and_field_masks_apply_to_every_path",
    "review_detokenize_respects_tenant_rows",
    "mcp_reads_only_what_the_caller_may_read",
    "the_chat_answers_from_the_users_data_within_its_limits",
    "a_scanner_that_cant_answer_holds_uploads",
    "quarantine_never_reaches_a_replica",
    "approvals_hold_uploads_until_reviewed",
    "approvals_keep_existing_files_count_pending_email_and_restore",
    "file_approvals_route_to_the_submissions_partition",
    "the_restore_drill_proves_a_backup_and_catches_a_broken_one",
    "an_overseer_without_quorum_refuses_writes",
    "review_idempotent_retry_still_requires_replica_acks",
    "security_events_are_audited_and_survive_restarts",
    "release_sig::tests::a_release_signature_verifies_and_nothing_else_does",
)
def missing(text):
    lines = set(line.strip() for line in text.splitlines())
    return [t for t in REQUIRED if f"test {t} ... ok" not in lines]

if __name__ == "__main__":
    absent = missing(Path(sys.argv[1]).read_text(errors="replace"))
    if absent:
        sys.exit("Expected passing test lines missing (check for renames, skips or formatting): " + ", ".join(absent))
    print(f"{len(REQUIRED)} required test names reported ok. Check the assertions separately.")
