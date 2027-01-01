drain-open = Vider…
drain-title = Vider le nœud
drain-node = Nœud { $node }, contexte { $context }
drain-already-running = Un autre vidage est en cours. Un seul est possible à la fois.
drain-intro = Le nœud est fermé aux nouveaux pods, puis ses pods sont évincés. Les PodDisruptionBudgets sont respectés.
drain-loading = Liste des pods du nœud…
drain-evict = { $count ->
    [0] Aucun pod à évincer
    [one] { $count } pod à évincer
   *[other] { $count } pods à évincer
}
drain-skip = { $count ->
    [one] { $count } pod reste
   *[other] { $count } pods restent
}
drain-skip-mirror = Pod statique, lancé par le nœud lui-même
drain-skip-daemonset = Géré par un Daemon Set
drain-pod-unmanaged = Sans contrôleur : rien ne le recrée
drain-pod-empty-dir = Ses données emptyDir seront perdues
drain-allow-unmanaged = { $count ->
    [one] Évincer le pod qu'aucun contrôleur ne recrée
   *[other] Évincer les { $count } pods qu'aucun contrôleur ne recrée
}
drain-allow-empty-dir = { $count ->
    [one] Supprimer les données emptyDir de { $count } pod
   *[other] Supprimer les données emptyDir de { $count } pods
}
drain-needs-choice = Cochez les choix ci-dessus pour vider ce nœud.
drain-grace = Remplacer le délai de grâce des pods
drain-timeout = Abandonner après
drain-start = Vider
drain-running = { $total ->
    [0] Vidage de { $node }…
   *[other] Vidage de { $node } : { $gone } pods disparus sur { $total }
}
drain-stopping = Arrêt du vidage de { $node }…
drain-ended-drained = { $node } est vidé.
drain-ended-blocked = Le vidage de { $node } n'a évincé aucun pod : des pods apparus depuis l'aperçu demandent un choix. Relancez le vidage.
drain-ended-incomplete = Le vidage de { $node } est terminé, mais certains pods n'ont pas pu être évincés.
drain-ended-timeout = Le vidage de { $node } a atteint sa durée limite.
drain-ended-stopped = Le vidage de { $node } a été arrêté.
drain-ended-context = Le vidage de { $node } a été arrêté car vous avez quitté le contexte { $context }.
drain-ended-uncordoned = Le vidage de { $node } a été arrêté : le nœud n'est pas fermé aux nouveaux pods.
drain-ended-node-gone = Le vidage de { $node } a été arrêté : le nœud a été supprimé, et un autre porte peut-être son nom.
drain-ended-failed = Le vidage de { $node } a échoué.
drain-unchecked = La dernière vérification a échoué, nouvel essai : { $message }
drain-stop-help = Si vous arrêtez, le nœud reste fermé aux nouveaux pods et les pods évincés ne sont pas rétablis.
drain-after = Le nœud reste fermé aux nouveaux pods jusqu'à ce que vous le rouvriez. Les pods évincés ne sont pas rétablis.
drain-after-lost = Les pods évincés ne sont pas rétablis.
drain-after-uncertain = Aucun pod n'a été évincé. Vérifiez dans la liste des nœuds si le nœud est fermé aux nouveaux pods.
drain-stop = Arrêter
drain-hide = Masquer
drain-close = Fermer
drain-view = Voir
drain-dismiss = Ignorer
drain-pod-waiting = En attente
drain-pod-untouched = Non évincé
drain-pod-requesting = Éviction demandée
drain-pod-unknown = Éviction demandée, réponse inconnue
drain-pod-refused = Refusée pour l'instant, nouvel essai prévu
drain-pod-not-evicted = Non évincé
drain-pod-terminating = Évincé, en cours d'arrêt
drain-pod-still-terminating = Évincé, toujours en cours d'arrêt
drain-pod-gone = Disparu
drain-pod-failed = Échec
drain-close-title = Un vidage est en cours
drain-close-prompt = Quitter arrête le vidage. Le nœud reste fermé aux nouveaux pods et les pods évincés ne sont pas rétablis.
drain-close-confirm = Arrêter et quitter
drain-close-cancel = Continuer le vidage
