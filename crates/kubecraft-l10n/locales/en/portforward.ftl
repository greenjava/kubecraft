portforward-title = Port Forwarding
portforward-ports = Ports
portforward-manual-tcp = Forward a custom TCP port…
portforward-forward-button = Forward…
portforward-remove-button = Remove
portforward-kind-pod = Pod
portforward-kind-service = Service
portforward-remote-port = Remote port
portforward-local-port = Local port to forward from
portforward-local-port-hint = Random
portforward-local-port-help = Leave the local port empty for a random free port.
portforward-listen-address = Listen address
portforward-listen-loopback = 127.0.0.1 (loopback only)
portforward-start = Start
portforward-save = Save
portforward-store-error = Port-forward store error: { $message }
portforward-store-refused = Port forwards could not be loaded; fix or remove portforwards.json, then reload them before saving.
portforward-store-reload = Reload port forwards
portforward-items-count = { $count ->
    [one] { $count } item
   *[other] { $count } items
}
portforward-other-contexts = Saved forwards from other contexts
portforward-other-contexts-help = These rules belong to another cluster context or one no longer in the kubeconfig. Delete them if no longer needed.
portforward-orphan-label = { $kind }: { $namespace }/{ $name } (port { $port }) — { $context }
portforward-delete-title = Delete port forward
portforward-delete-confirm = Delete this saved port forward?
portforward-delete-confirm-multiple = { $count ->
    [one] Delete this saved port forward?
   *[other] Delete these { $count } saved port forwards?
}
portforward-delete-target = { $kind }: { $namespace }/{ $name } (port { $port })
portforward-empty = Item list is empty
portforward-dialog-title = Port Forwarding for { $target }
portforward-dialog-edit-title = Edit Port Forward for { $target }
portforward-details-title = Port Forward: { $target }
portforward-details-resource-name = Resource Name
portforward-open = Open
portforward-edit = Edit
portforward-delete = Delete
portforward-copy = Copy address
portforward-stop = Stop
portforward-stop-not-saved = Forward stopped, but the stopped state could not be saved: { $message }
portforward-retry = Retry
portforward-col-kind = Kind
portforward-col-pod-port = Pod Port
portforward-col-local-port = Local Port
portforward-col-protocol = Protocol
portforward-col-address = Address
portforward-col-actions = Actions
portforward-status-inactive = Stopped
portforward-status-queued = Queued…
portforward-status-stopped-unsaved = Stopped (not saved)
portforward-status-starting = Starting…
portforward-status-active = Active
portforward-status-failed = Failed
portforward-detail-pod = Pod: { $pod }
portforward-error-context = Select a cluster context first.
portforward-error-runtime = The background runtime is unavailable: { $message }
portforward-error-namespace = Enter a namespace.
portforward-error-remote-port = Remote port must be between 1 and 65535.
portforward-error-local-port = Local port must be between 1 and 65535, or empty for a random port.
portforward-error-local-port-used = Local port { $port } is already used by another forward in this context.
portforward-error-duplicate = This port forward is already configured.
portforward-error-max = The maximum of { $count } saved port forwards was reached.
portforward-error-missing = This port forward no longer exists.
