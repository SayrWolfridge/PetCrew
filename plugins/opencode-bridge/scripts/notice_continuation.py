"""Continuation contract shared by notice prompts and pickup responses."""

NOTICE_CONTINUATION = (
    "Finish only this notification branch. Reconcile the latest authorized assignment "
    "with its durable outcome ledger, including instructions received after this notice "
    "and before or after compaction. Continue its next available authorized action in "
    "the same turn. If that action awaits a future worker event or user-only gate, "
    "record the exact owner, trigger and remainder, then yield. End quietly only when "
    "this notification is the sole work for this turn or all remaining work is genuinely waiting. "
    "An empty return list and already_closed describe notification bookkeeping only. "
    "During recovery, consume only the notice in the current incoming user message; "
    "treat previously handled notices in conversation history as historical evidence."
)

def continuation_guard():
    return {"scope": "notification_branch", "project_completion": "not_assessed",
            "instruction": NOTICE_CONTINUATION}
