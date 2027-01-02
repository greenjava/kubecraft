# La recherche de pages et d'objets de tout type.
search-title = Rechercher
search-tooltip = Rechercher des pages et des ressources ({ $shortcut })
search-hint = Page, nom de ressource ou namespace
search-help = Affinez avec kind:deploy,svc et ns:shop. Tous les mots doivent correspondre. Les événements ne sont cherchés qu'avec kind:event.
search-keys = Haut et Bas pour se déplacer, Entrée pour ouvrir, Échap pour fermer
search-close = Fermer
search-again = Relancer la recherche
search-page = Page
search-page-label = { $page }, page
search-object-label = { $name }, { $kind }, namespace { $namespace }
search-cluster-object-label = { $name }, { $kind }
search-none = Aucune page ni ressource trouvée.
search-more = Les { $shown } meilleurs résultats sur { $total } sont affichés ; précisez la recherche.
search-unreachable = Le cluster n'a pas encore répondu : seules les pages et les ressources déjà trouvées sont affichées.
search-running = Recherche… { $done } types lus sur { $total }.
search-complete = { $total ->
    [one] { $total } type parcouru.
   *[other] { $total } types parcourus.
}
search-incomplete = Recherche incomplète : des ressources peuvent manquer.
search-gaps = Ce qui manque
search-gap-denied = Pas le droit de lister : { $kinds }.
search-gap-limited = Cherchés seulement dans { $namespaces } : { $kinds }.
search-gap-truncated = Lecture interrompue (limite de { $max } par type et { $all } au total) : { $kinds }.
search-gap-namespaces = Les types qui ne peuvent pas être listés partout sont cherchés dans { $max } namespaces au plus ; le namespace choisi passe en premier.
search-gap-failed = Lecture impossible ({ $error }) : { $kinds }.
search-gap-kinds = { $count } types ont été ignorés car une recherche en lit au plus { $max } ; ajoutez kind: pour choisir.
search-names-more = { $names } et { $count } de plus
