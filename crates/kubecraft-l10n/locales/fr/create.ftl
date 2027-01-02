create-tooltip = Créer des ressources depuis du YAML
create-title = Créer des ressources
create-target = Cluster : { $context }
create-namespace = Namespace
create-namespace-hint = Utilisé pour les objets dont le YAML n'indique aucun namespace.
create-namespace-pick = Choisir…
create-namespace-invalid = Saisissez un namespace valide : lettres minuscules, chiffres et tirets.
create-template = Modèle
create-open-file = Ouvrir un fichier…
create-hint = Collez du YAML ici, ouvrez un fichier ou partez d'un modèle. Séparez plusieurs objets par ---
create-note = Rien n'est créé avant votre relecture.
create-added = Ajouté après votre texte, dans un document séparé.
create-too-large = Le texte dépasse { $size } Kio. Découpez-le en plusieurs parties.
create-file-error = Impossible de lire le fichier : { $error }
create-file-irregular = Choisissez un fichier ordinaire.
create-review = Vérifier et relire
create-reading = Lecture du fichier…
create-checking = Vérification par le serveur d'API…
create-review-title = Relire les nouvelles ressources
create-result-title = Résultat
create-check-accepted = Accepté par le serveur d'API (simulation).
create-waits-namespace = Pas encore vérifié : le namespace « { $name } » est créé d'abord.
create-waits-definition = Pas encore vérifié : la définition « { $name } » est créée d'abord.
create-failure-exists = Existe déjà. Il reste inchangé ; modifiez-le plutôt depuis ses détails.
create-failure-duplicate = Le même objet figure plus haut dans le texte. Supprimez l'un des deux.
create-failure-unknown-kind = Le cluster n'a pas de type « { $kind } » dans { $api }. Vérifiez ces deux valeurs ou installez la définition qui le fournit.
create-failure-discovery = Le cluster n'a pas pu indiquer s'il connaît ce type : { $message }
create-failure-not-creatable = Les objets de ce type ne peuvent pas être créés.
create-failure-missing-namespace = Le namespace « { $name } » n'existe pas. Créez-le d'abord, ajoutez-le au texte ou choisissez-en un autre.
create-failure-forbidden = Vous n'avez pas le droit de créer cet objet. Il faut le verbe « create » sur { $resource } dans le namespace { $namespace }. { $message }
create-failure-forbidden-cluster = Vous n'avez pas le droit de créer cet objet. Il faut le verbe « create » sur { $resource } pour tout le cluster. { $message }
create-failure-refused = Refusé : { $message }
create-failure-unavailable = Aucun verdict du serveur d'API : { $message }
create-ready = Rien n'a encore été créé.
create-waiting = Rien n'a encore été créé. Certains objets ne peuvent être vérifiés que pendant la création et peuvent donc encore être refusés.
create-unchecked = Certains objets n'ont pas pu être vérifiés. Vous pouvez quand même les créer, mais ils peuvent être refusés.
create-existing = { $count ->
    [one] { $count } objet existe déjà et sera ignoré.
   *[other] { $count } objets existent déjà et seront ignorés.
}
create-nothing = Tous ces objets existent déjà. Il n'y a rien à créer.
create-blocked = { $count ->
    [one] { $count } objet doit être corrigé avant toute création.
   *[other] { $count } objets doivent être corrigés avant toute création.
}
create-confirm = { $count ->
    [0] Créer
    [one] Créer { $count } objet
   *[other] Créer { $count } objets
}
create-confirm-unchecked = { $count ->
    [0] Créer
    [one] Créer { $count } objet sans vérification complète
   *[other] Créer { $count } objets sans vérification complète
}
create-running = Création… { $created } sur { $total }
create-created = Créé.
create-unknown = La réponse a été perdue : l'objet a peut-être été créé. Réessayer est sans risque, un objet existant reste inchangé. { $message }
create-unknown-generated = La réponse a été perdue : l'objet a peut-être été créé. Cherchez-le avant de le recréer, car son nom est généré. { $message }
create-not-tried = Pas encore créé.
create-not-tried-namespace = Non tenté : le namespace « { $name } » n'est pas prêt.
create-not-tried-definition = Non tenté : la définition « { $name } » n'est pas prête.
create-done = { $count ->
    [one] { $count } objet créé.
   *[other] Les { $count } objets ont été créés.
}
create-partial = { $created } sur { $total } objets créés. Ils restent dans le cluster ; les autres sont expliqués ci-dessus.
create-retry = { $count ->
    [one] Réessayer l'objet restant
   *[other] Réessayer les { $count } objets restants
}
create-leave-title = Création en cours
create-leave-prompt = Des objets sont encore en cours de création. Quitter arrête après celui en cours d'envoi, qui peut encore être créé, et vous ne verrez pas les résultats. Ce qui a été créé reste.
create-leave-stop = Arrêter et quitter
create-leave-stay = Attendre
