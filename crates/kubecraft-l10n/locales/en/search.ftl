# The search dialog for pages and objects of any kind.
search-title = Search
search-tooltip = Search pages and resources ({ $shortcut })
search-hint = Page, resource name or namespace
search-help = Narrow with kind:deploy,svc and ns:shop. All words have to match. Events are only searched with kind:event.
search-keys = Up and Down to move, Enter to open, Esc to close
search-close = Close
search-again = Search again
search-page = Page
search-page-label = { $page }, page
search-object-label = { $name }, { $kind }, namespace { $namespace }
search-cluster-object-label = { $name }, { $kind }
search-none = No page or resource found.
search-more = The { $shown } best of { $total } matches are shown; refine the search.
search-unreachable = The cluster has not answered yet, so only pages and resources found earlier are shown.
search-running = Searching… { $done } of { $total } kinds read.
search-complete = { $total ->
    [one] { $total } kind searched.
   *[other] { $total } kinds searched.
}
search-incomplete = Incomplete search: resources may be missing.
search-gaps = What is missing
search-gap-denied = No permission to list: { $kinds }.
search-gap-limited = Only searched in { $namespaces }: { $kinds }.
search-gap-truncated = Not read to the end (limit of { $max } per kind and { $all } in total): { $kinds }.
search-gap-namespaces = Kinds that cannot be listed everywhere are searched in at most { $max } namespaces; the picked namespace comes first.
search-gap-failed = Could not be read ({ $error }): { $kinds }.
search-gap-kinds = { $count } kinds were skipped because a search reads at most { $max }; add kind: to choose.
search-names-more = { $names } and { $count } more
