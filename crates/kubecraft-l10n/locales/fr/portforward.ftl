portforward-title = Redirection de ports
portforward-ports = Ports
portforward-manual-tcp = Rediriger un port TCP personnalisé…
portforward-forward-button = Rediriger…
portforward-remove-button = Supprimer
portforward-kind-pod = Pod
portforward-kind-service = Service
portforward-remote-port = Port distant
portforward-local-port = Port local de redirection
portforward-local-port-hint = Aléatoire
portforward-local-port-help = Laissez le port local vide pour obtenir un port libre aléatoire.
portforward-listen-address = Adresse d'écoute
portforward-listen-loopback = 127.0.0.1 (boucle locale uniquement)
portforward-start = Démarrer
portforward-save = Enregistrer
portforward-store-error = Erreur du stockage des redirections : { $message }
portforward-store-refused = Les redirections de ports n'ont pas pu être chargées ; corrigez ou supprimez portforwards.json, puis rechargez-les avant d'enregistrer.
portforward-store-reload = Recharger les redirections
portforward-items-count = { $count ->
    [one] { $count } élément
   *[other] { $count } éléments
}
portforward-other-contexts = Redirections enregistrées d'autres contextes
portforward-other-contexts-help = Ces règles appartiennent à un autre contexte de cluster ou à un contexte retiré du kubeconfig. Supprimez-les si elles ne sont plus utiles.
portforward-orphan-label = { $kind } : { $namespace }/{ $name } (port { $port }) — { $context }
portforward-delete-title = Supprimer la redirection
portforward-delete-confirm = Supprimer cette redirection enregistrée ?
portforward-delete-confirm-multiple = { $count ->
    [one] Supprimer cette redirection enregistrée ?
   *[other] Supprimer ces { $count } redirections enregistrées ?
}
portforward-delete-target = { $kind } : { $namespace }/{ $name } (port { $port })
portforward-empty = La liste est vide
portforward-dialog-title = Redirection de ports pour { $target }
portforward-dialog-edit-title = Modifier la redirection pour { $target }
portforward-details-title = Redirection : { $target }
portforward-details-resource-name = Nom de la ressource
portforward-open = Ouvrir
portforward-edit = Modifier
portforward-delete = Supprimer
portforward-copy = Copier l'adresse
portforward-stop = Arrêter
portforward-stop-not-saved = Redirection arrêtée, mais l'état arrêté n'a pas pu être enregistré : { $message }
portforward-retry = Réessayer
portforward-col-kind = Type
portforward-col-pod-port = Port du pod
portforward-col-local-port = Port local
portforward-col-protocol = Protocole
portforward-col-address = Adresse
portforward-col-actions = Actions
portforward-status-inactive = Arrêtée
portforward-status-queued = En file…
portforward-status-stopped-unsaved = Arrêtée (non enregistrée)
portforward-status-starting = Démarrage…
portforward-status-active = Active
portforward-status-failed = Échec
portforward-detail-pod = Pod : { $pod }
portforward-error-context = Sélectionnez d'abord un contexte de cluster.
portforward-error-runtime = Le runtime en arrière-plan est indisponible : { $message }
portforward-error-namespace = Saisissez un namespace.
portforward-error-remote-port = Le port distant doit être compris entre 1 et 65535.
portforward-error-local-port = Le port local doit être compris entre 1 et 65535, ou vide pour un port aléatoire.
portforward-error-local-port-used = Le port local { $port } est déjà utilisé par une autre redirection dans ce contexte.
portforward-error-duplicate = Cette redirection de port est déjà configurée.
portforward-error-max = Le maximum de { $count } redirections enregistrées est atteint.
portforward-error-missing = Cette redirection de port n'existe plus.
