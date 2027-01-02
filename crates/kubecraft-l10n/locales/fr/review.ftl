yaml-tab-unsaved = YAML (non enregistré)
yaml-unsaved = Modifications non enregistrées
yaml-nothing-to-save = Rien à enregistrer
yaml-saved = Modifications enregistrées
yaml-already-saved = Le serveur contient déjà ces modifications
yaml-outdated = Cette ressource a changé sur le serveur. Vos modifications sont conservées ; l'enregistrement montrera ce qui a changé.
yaml-missing = Cette ressource n'existe plus sur le serveur. Votre texte est conservé ici pour que vous puissiez le copier.
yaml-overlaps = Aussi modifiés sur le serveur ; vos modifications remplacent ces champs : { $fields }
yaml-leave-title = Modifications non enregistrées
yaml-leave-prompt = Vos modifications YAML ne sont pas enregistrées. Quitter et les perdre ?
yaml-reload-prompt = Vos modifications YAML ne sont pas enregistrées. Recharger et les perdre ?
yaml-leave-discard = Abandonner les modifications
yaml-leave-stay = Continuer l'édition
review-title = Vérifier les modifications
review-confirm = Confirmer et enregistrer
review-confirm-unchecked = Enregistrer sans vérification
review-back = Revenir à l'édition
review-no-changes = Le YAML modifié décrit le même objet. Il n'y a rien à enregistrer.
review-summary = { $added ->
    [one] { $added } ligne ajoutée
   *[other] { $added } lignes ajoutées
}, { $removed ->
    [one] { $removed } ligne supprimée
   *[other] { $removed } lignes supprimées
}
review-skipped = ⋯ { $count ->
    [one] { $count } ligne inchangée
   *[other] { $count } lignes inchangées
}
review-clipped = Certaines lignes modifiées sont trop longues pour être affichées en entier. Vérifiez-les dans l'éditeur.
review-check-running = Vérification par le serveur d'API…
review-check-accepted = Le serveur d'API accepte cette modification (simulation).
review-check-rejected = Le serveur d'API refuse cette modification :
review-check-unavailable = Le serveur d'API n'a pas pu vérifier cette modification. Vous pouvez l'enregistrer quand même, mais elle peut être refusée :
review-saving = Enregistrement…
review-secret-unchanged = (masqué, inchangé)
review-secret-previous = (masqué, ancienne valeur)
review-secret-changed = (masqué, nouvelle valeur)
review-secret-hidden = (masqué)
conflict-title = La ressource a changé sur le serveur
conflict-explain = Rien n'a été enregistré et vos modifications sont conservées. Voici ce qui a changé sur le serveur depuis le début de l'édition :
conflict-recreated = Cette ressource a été supprimée puis recréée. Rien n'a été enregistré et vos modifications sont conservées pour que vous puissiez les copier. Voici en quoi la nouvelle diffère de celle que vous avez modifiée :
conflict-no-visible-change = Seules des métadonnées internes ont changé.
conflict-reapply = Réappliquer mes modifications
conflict-reload = Abandonner mes modifications et recharger
