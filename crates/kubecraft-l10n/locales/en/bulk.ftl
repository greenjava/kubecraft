table-sort-ascending = Sort in ascending order
table-sort-descending = Sort in descending order
table-sort-default = Back to the default order
table-sorted-ascending = { $column }, sorted in ascending order
table-sorted-descending = { $column }, sorted in descending order
table-select-row = Select { $name }
table-select-all = { $count ->
    [one] Select the row shown
   *[other] Select the { $count } rows shown
}
bulk-selected = { $count } selected
bulk-hidden = { $count ->
    [one] 1 hidden by the filter
   *[other] { $count } hidden by the filter
}
bulk-clear = Clear selection
bulk-delete = Delete…
bulk-scale = Scale…
bulk-delete-title = { $count ->
    [one] Delete 1 object
   *[other] Delete { $count } objects
}
bulk-delete-confirm = { $count ->
    [one] Delete 1 object
   *[other] Delete { $count } objects
}
bulk-deleted = { $count ->
    [one] 1 deletion accepted
   *[other] { $count } deletions accepted
}
bulk-scale-title = { $count ->
    [one] Scale 1 object
   *[other] Scale { $count } objects
}
bulk-scale-confirm = { $count ->
    [one] Scale 1 object
   *[other] Scale { $count } objects
}
bulk-scaled = { $count ->
    [one] 1 object scaled
   *[other] { $count } objects scaled
}
bulk-kind = Kind
bulk-context = Context
bulk-namespaces = Namespaces
bulk-more-namespaces = { $count ->
    [one] and 1 more
   *[other] and { $count } more
}
bulk-warn-namespaces = Deleting a namespace deletes everything in it.
bulk-warn-definitions = Deleting a definition deletes all of its custom resources, in every namespace.
bulk-includes-hidden = { $count ->
    [one] 1 of them is hidden by the current filter.
   *[other] { $count } of them are hidden by the current filter.
}
bulk-leave-out = Leave out
bulk-progress = { $done } of { $total } finished
bulk-stopping = Stopping: { $done } of { $total } finished, waiting for the requests already sent
bulk-stop = Stop
bulk-retry = { $count ->
    [one] Retry 1 object
   *[other] Retry { $count } objects
}
bulk-failed = { $count ->
    [one] 1 object failed
   *[other] { $count } objects failed
}
bulk-replaced-count = { $count ->
    [one] 1 object was replaced by a new one of the same name and left alone
   *[other] { $count } objects were replaced by new ones of the same name and left alone
}
bulk-skipped-count = { $count ->
    [one] 1 object was not processed
   *[other] { $count } objects were not processed
}
bulk-first-error = First error: { $error }
bulk-item-scale = { $name }: { $from } to { $to } replicas
bulk-item-hidden = { $name } — hidden by the filter
bulk-item-waiting = { $name } — waiting
bulk-item-done = { $name } — done
bulk-item-gone = { $name } — already deleted
bulk-item-replaced = { $name } — replaced, left alone
bulk-item-skipped = { $name } — not processed
bulk-item-failed = { $name } — { $error }
