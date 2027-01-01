drain-open = Drain…
drain-title = Drain node
drain-node = Node { $node }, context { $context }
drain-already-running = Another drain is running. Only one runs at a time.
drain-intro = The node is cordoned, then its pods are evicted. PodDisruptionBudgets are respected.
drain-loading = Listing the pods of the node…
drain-evict = { $count ->
    [0] No pod to evict
    [one] { $count } pod to evict
   *[other] { $count } pods to evict
}
drain-skip = { $count ->
    [one] { $count } pod stays
   *[other] { $count } pods stay
}
drain-skip-mirror = Static pod, run by the node itself
drain-skip-daemonset = Managed by a Daemon Set
drain-pod-unmanaged = No controller: nothing creates it again
drain-pod-empty-dir = Its emptyDir data will be lost
drain-allow-unmanaged = { $count ->
    [one] Evict the pod that no controller creates again
   *[other] Evict the { $count } pods that no controller creates again
}
drain-allow-empty-dir = { $count ->
    [one] Delete the emptyDir data of { $count } pod
   *[other] Delete the emptyDir data of { $count } pods
}
drain-needs-choice = Tick the choices above to drain this node.
drain-grace = Replace the grace period of the pods
drain-timeout = Give up after
drain-start = Drain
drain-running = { $total ->
    [0] Draining { $node }…
   *[other] Draining { $node }: { $gone } of { $total } pods gone
}
drain-stopping = Stopping the drain of { $node }…
drain-ended-drained = { $node } is drained.
drain-ended-blocked = The drain of { $node } did not evict any pod: pods that appeared since the preview need a choice. Open the drain again.
drain-ended-incomplete = The drain of { $node } ended, but some pods could not be evicted.
drain-ended-timeout = The drain of { $node } reached its time limit.
drain-ended-stopped = The drain of { $node } was stopped.
drain-ended-context = The drain of { $node } was stopped because you left the context { $context }.
drain-ended-uncordoned = The drain of { $node } was stopped: the node is not cordoned, so new pods can come to it.
drain-ended-node-gone = The drain of { $node } was stopped: the node was deleted, and another one may have its name.
drain-ended-failed = The drain of { $node } failed.
drain-unchecked = The last check failed, trying again: { $message }
drain-stop-help = If you stop, the node stays cordoned and evicted pods are not restored.
drain-after = The node stays cordoned until you uncordon it. Evicted pods are not restored.
drain-after-lost = Evicted pods are not restored.
drain-after-uncertain = No pod was evicted. Check in the node list whether the node is cordoned.
drain-stop = Stop
drain-hide = Hide
drain-close = Close
drain-view = View
drain-dismiss = Dismiss
drain-pod-waiting = Waiting
drain-pod-untouched = Not evicted
drain-pod-requesting = Requesting the eviction
drain-pod-unknown = Eviction requested, answer unknown
drain-pod-refused = Refused for now, trying again
drain-pod-not-evicted = Not evicted
drain-pod-terminating = Evicted, ending
drain-pod-still-terminating = Evicted, still ending
drain-pod-gone = Gone
drain-pod-failed = Failed
drain-close-title = A drain is running
drain-close-prompt = Quitting stops the drain. The node stays cordoned and evicted pods are not restored.
drain-close-confirm = Stop and quit
drain-close-cancel = Keep draining
