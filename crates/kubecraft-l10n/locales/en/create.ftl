create-tooltip = Create resources from YAML
create-title = Create resources
create-target = Cluster: { $context }
create-namespace = Namespace
create-namespace-hint = Used for objects whose YAML sets no namespace.
create-namespace-pick = Choose…
create-namespace-invalid = Enter a valid namespace: lowercase letters, digits and hyphens.
create-template = Template
create-open-file = Open file…
create-hint = Paste YAML here, open a file or start from a template. Separate several objects with ---
create-note = Nothing is created before you have reviewed it.
create-added = Added after your text, as a separate document.
create-too-large = The text is larger than { $size } KiB. Split it into smaller parts.
create-file-error = The file could not be read: { $error }
create-file-irregular = Choose a regular file.
create-review = Check and review
create-reading = Reading the file…
create-checking = Checking with the API server…
create-review-title = Review new resources
create-result-title = Result
create-check-accepted = Accepted by the API server (dry run).
create-waits-namespace = Not checked yet: namespace “{ $name }” is created first.
create-waits-definition = Not checked yet: the definition “{ $name }” is created first.
create-failure-exists = Already exists. It is left unchanged; edit it from its details instead.
create-failure-duplicate = The same object appears earlier in the text. Remove one of them.
create-failure-unknown-kind = The cluster has no kind “{ $kind }” in { $api }. Check both values, or install the definition that provides it.
create-failure-discovery = The cluster could not say whether it knows this kind: { $message }
create-failure-not-creatable = Objects of this kind cannot be created.
create-failure-missing-namespace = Namespace “{ $name }” does not exist. Create it first, add it to the text or choose another one.
create-failure-forbidden = You may not create this. It needs the “create” verb on { $resource } in namespace { $namespace }. { $message }
create-failure-forbidden-cluster = You may not create this. It needs the “create” verb on { $resource } for the whole cluster. { $message }
create-failure-refused = Refused: { $message }
create-failure-unavailable = No verdict from the API server: { $message }
create-ready = Nothing has been created yet.
create-waiting = Nothing has been created yet. Some objects can only be checked while they are created, so they may still be refused.
create-unchecked = Some objects could not be checked. You can still create them, but they may be refused.
create-existing = { $count ->
    [one] { $count } object already exists and will be skipped.
   *[other] { $count } objects already exist and will be skipped.
}
create-nothing = All these objects already exist. There is nothing to create.
create-blocked = { $count ->
    [one] { $count } object has to be corrected before anything is created.
   *[other] { $count } objects have to be corrected before anything is created.
}
create-confirm = { $count ->
    [0] Create
    [one] Create { $count } object
   *[other] Create { $count } objects
}
create-confirm-unchecked = { $count ->
    [0] Create
    [one] Create { $count } object without full check
   *[other] Create { $count } objects without full check
}
create-running = Creating… { $created } of { $total } created
create-created = Created.
create-unknown = The answer was lost, so it may have been created. Retrying is safe: an existing object is left unchanged. { $message }
create-unknown-generated = The answer was lost, so it may have been created. Look for it before creating it again, because its name is generated. { $message }
create-not-tried = Not created yet.
create-not-tried-namespace = Not tried: namespace “{ $name }” is not ready.
create-not-tried-definition = Not tried: the definition “{ $name }” is not ready.
create-done = { $count ->
    [one] { $count } object created.
   *[other] All { $count } objects created.
}
create-partial = { $created } of { $total } objects created. They stay in the cluster; the others are explained above.
create-retry = { $count ->
    [one] Retry the remaining object
   *[other] Retry the { $count } remaining objects
}
create-leave-title = Creation in progress
create-leave-prompt = Objects are still being created. Leaving stops after the one being sent, which may still be created, and you will not see the results. What was created stays.
create-leave-stop = Stop and leave
create-leave-stay = Wait
