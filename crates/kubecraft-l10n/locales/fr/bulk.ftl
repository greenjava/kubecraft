table-sort-ascending = Trier par ordre croissant
table-sort-descending = Trier par ordre décroissant
table-sort-default = Revenir à l'ordre par défaut
table-sorted-ascending = { $column }, tri croissant
table-sorted-descending = { $column }, tri décroissant
table-select-row = Sélectionner { $name }
table-select-all = { $count ->
    [one] Sélectionner la ligne affichée
   *[other] Sélectionner les { $count } lignes affichées
}
bulk-selected = { $count ->
    [one] { $count } sélectionné
   *[other] { $count } sélectionnés
}
bulk-hidden = { $count ->
    [one] { $count } masqué par le filtre
   *[other] { $count } masqués par le filtre
}
bulk-clear = Tout désélectionner
bulk-delete = Supprimer…
bulk-scale = Mettre à l'échelle…
bulk-delete-title = { $count ->
    [one] Supprimer { $count } objet
   *[other] Supprimer { $count } objets
}
bulk-delete-confirm = { $count ->
    [one] Supprimer { $count } objet
   *[other] Supprimer { $count } objets
}
bulk-deleted = { $count ->
    [one] { $count } suppression acceptée
   *[other] { $count } suppressions acceptées
}
bulk-scale-title = { $count ->
    [one] Mettre à l'échelle { $count } objet
   *[other] Mettre à l'échelle { $count } objets
}
bulk-scale-confirm = { $count ->
    [one] Mettre à l'échelle { $count } objet
   *[other] Mettre à l'échelle { $count } objets
}
bulk-scaled = { $count ->
    [one] { $count } objet mis à l'échelle
   *[other] { $count } objets mis à l'échelle
}
bulk-kind = Type
bulk-context = Contexte
bulk-namespaces = Namespaces
bulk-more-namespaces = { $count ->
    [one] et { $count } autre
   *[other] et { $count } autres
}
bulk-warn-namespaces = Supprimer un namespace supprime tout ce qu'il contient.
bulk-warn-definitions = Supprimer une définition supprime toutes ses ressources personnalisées, dans tous les namespaces.
bulk-includes-hidden = { $count ->
    [one] { $count } d'entre eux est masqué par le filtre actuel.
   *[other] { $count } d'entre eux sont masqués par le filtre actuel.
}
bulk-leave-out = Exclure
bulk-progress = { $done } sur { $total } terminés
bulk-stopping = Arrêt en cours : { $done } sur { $total } terminés, attente des requêtes déjà envoyées
bulk-stop = Arrêter
bulk-retry = { $count ->
    [one] Réessayer pour { $count } objet
   *[other] Réessayer pour { $count } objets
}
bulk-failed = { $count ->
    [one] { $count } objet en échec
   *[other] { $count } objets en échec
}
bulk-replaced-count = { $count ->
    [one] { $count } objet a été remplacé par un nouveau de même nom et n'a pas été touché
   *[other] { $count } objets ont été remplacés par de nouveaux de même nom et n'ont pas été touchés
}
bulk-skipped-count = { $count ->
    [one] { $count } objet n'a pas été traité
   *[other] { $count } objets n'ont pas été traités
}
bulk-first-error = Première erreur : { $error }
bulk-item-scale = { $name } : de { $from } à { $to } réplicas
bulk-item-hidden = { $name } — masqué par le filtre
bulk-item-waiting = { $name } — en attente
bulk-item-done = { $name } — terminé
bulk-item-gone = { $name } — déjà supprimé
bulk-item-replaced = { $name } — remplacé, non touché
bulk-item-skipped = { $name } — non traité
bulk-item-failed = { $name } — { $error }
