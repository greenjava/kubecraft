yaml-tab-unsaved = YAML (unsaved)
yaml-unsaved = Unsaved changes
yaml-nothing-to-save = Nothing to save
yaml-saved = Changes saved
yaml-already-saved = The server already has these changes
yaml-outdated = This resource changed on the server. Your edits are kept; saving will show what changed.
yaml-missing = This resource no longer exists on the server. Your text is kept here so you can copy it.
yaml-overlaps = Also changed on the server; your edits replace these fields: { $fields }
yaml-leave-title = Unsaved changes
yaml-leave-prompt = Your YAML edits are not saved. Leave and lose them?
yaml-reload-prompt = Your YAML edits are not saved. Reload and lose them?
yaml-leave-discard = Discard edits
yaml-leave-stay = Keep editing
review-title = Review changes
review-confirm = Confirm and save
review-confirm-unchecked = Save without check
review-back = Back to editing
review-no-changes = The edited YAML describes the same object. There is nothing to save.
review-summary = { $added ->
    [one] { $added } line added
   *[other] { $added } lines added
}, { $removed ->
    [one] { $removed } line removed
   *[other] { $removed } lines removed
}
review-skipped = ⋯ { $count ->
    [one] { $count } unchanged line
   *[other] { $count } unchanged lines
}
review-clipped = Some changed lines are too long to show whole. Check them in the editor.
review-check-running = Checking with the API server…
review-check-accepted = The API server accepts this change (dry run).
review-check-rejected = The API server refuses this change:
review-check-unavailable = The API server could not check this change. You can still save it, but it may be refused:
review-saving = Saving…
review-secret-unchanged = (hidden, unchanged)
review-secret-previous = (hidden, previous value)
review-secret-changed = (hidden, new value)
review-secret-hidden = (hidden)
conflict-title = The resource changed on the server
conflict-explain = Nothing was saved and your edits are kept. This is what changed on the server since you started:
conflict-recreated = This resource was deleted and created again. Nothing was saved and your edits are kept so you can copy them. This is how the new one differs from the one you edited:
conflict-no-visible-change = Only internal metadata changed.
conflict-reapply = Reapply my edits
conflict-reload = Discard edits and reload
