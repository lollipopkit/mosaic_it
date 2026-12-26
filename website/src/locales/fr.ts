import type { Copy } from './types';

export const fr: Copy = {
  meta: {
    lang: 'fr',
    dir: 'ltr',
    title: 'MosaicIt — Masquage de confidentialité hors ligne',
    description:
      'Détectez et masquez vos informations privées dans les captures d’écran et photos entièrement hors ligne. Sans OCR, sans requête réseau et sans accès en lecture à votre photothèque.',
  },
  nav: {
    screenshots: 'Captures',
    features: 'Fonctionnalités',
    privacy: 'Confidentialité',
    download: 'Télécharger',
    docs: 'Docs',
    feedback: 'Retours',
    github: 'GitHub',
    languageLabel: 'Langue',
    cta: 'Télécharger',
  },
  hero: {
    titlePrefix: 'Masquez vos données privées,',
    titleSuffix: 'entièrement hors ligne.',
    subtitle:
      'MosaicIt détecte les noms, numéros de téléphone, adresses, montants, pièces d’identité, codes QR et visages directement sur l’appareil — sans OCR, sans code réseau et sans lire votre photothèque.',
    primaryAction: 'Télécharger MosaicIt',
    feedbackAction: 'Retour en ligne',
    githubAction: 'GitHub',
  },
  features: {
    title: 'Conçu pour un masquage rapide et vérifiable.',
    cards: [
      {
        tag: 'MosaicIt 0.10.0',
        title: 'Détection rapide et sobre sur ANE / GPU',
        description:
          'Les poids FP16 légers intégrés s’exécutent sur l’Apple Neural Engine (ANE / NPU via CoreML) et le GPU mobile Android (LiteRT) pour une inférence en quelques millisecondes, économe en batterie : 18 classes de données personnelles et visages YuNet détectés sans OCR, dictionnaires ni regex.',
      },
      {
        tag: '5 styles',
        title: 'Écrasement irréversible des pixels',
        description:
          'Choisissez Couleur unie, Couleur de fond, Mosaïque grise, Mosaïque colorée ou Bruit. Aucun ne lit les pixels à l’intérieur de la zone masquée, empêchant toute dépixellisation ou défloutage.',
      },
      {
        tag: 'Auto-vérification',
        title: 'Nouvelle analyse avant export',
        description:
          'Avant l’enregistrement ou le partage, MosaicIt peut relancer le détecteur sur l’image masquée pour signaler toute zone sensible encore visible.',
      },
      {
        tag: 'Lot & adaptatif',
        title: 'Traitement par lot et apprentissage local',
        description:
          'Ouvrez plusieurs captures d’écran d’un coup, recherchez des zones similaires sur tout le lot et laissez l’apprentissage local adapter les seuils à vos choix.',
      },
      {
        tag: 'Éditeur direct',
        title: 'Aperçu rapide, copie et partage système',
        description:
          'S’ouvre directement sur l’éditeur. Maintenez l’icône œil pour comparer avec l’original, copiez directement dans le presse-papiers ou importez via Partager, Ouvrir avec et glisser-déposer.',
      },
      {
        tag: 'Cœur Rust + CLI',
        title: 'CLI mosaic_it scriptable',
        description:
          'Le moteur partagé MosaicIt alimente l’application Flutter et une CLI autonome dédiée au masquage par lot et à la vérification BLAKE3 des modèles.',
      },
    ],
    classesTitle: '19 classes prises en charge',
  },
  privacy: {
    title: 'Zéro réseau. Zéro accès en lecture à vos photos.',
    factors: [
      {
        tag: 'Binaire hors ligne',
        title: 'Aucun code réseau dans l’application',
        description:
          'L’application embarque les poids du modèle et ne contient ni client HTTP, ni SDK d’analyse, ni rapporteur de plantages, ni droit réseau. La CI vérifie l’absence totale de dépendances réseau à chaque build.',
      },
      {
        tag: 'Sélecteur système uniquement',
        title: 'Aucune permission de lecture de la photothèque',
        description:
          'iOS utilise PHPickerViewController hors processus et l’enregistrement en écriture seule .addOnly. Android s’appuie sur le Photo Picker système et supprime les permissions transitives des manifestes de production.',
      },
    ],
    tableColArea: 'Périmètre',
    tableColDetail: 'Implémentation',
    rows: [
      {
        area: 'Traitement d’image',
        detail:
          'La détection, l’orientation EXIF et l’écrasement des pixels s’exécutent localement en Rust via FFI.',
      },
      {
        area: 'Irréversibilité du masquage',
        detail:
          'Couleur unie, Mosaïque grise et Bruit ignorent totalement les pixels source. Couleur de fond et Mosaïque colorée échantillonnent uniquement un anneau de 4 px à l’extérieur du cadre.',
      },
      {
        area: 'Retours de détection facultatifs',
        detail:
          'Signaler un oubli ou un faux positif ouvre mosaic.lollipopkit.com/feedback dans votre navigateur système via un #fragment d’URL qui n’apparaît jamais dans les journaux HTTP GET et est effacé via history.replaceState.',
      },
      {
        area: 'Open source reproductible',
        detail:
          'L’application, le cœur Rust, le worker de retours et les poids publiés sont distribués sous licence AGPL-3.0 avec sommes de contrôle BLAKE3.',
      },
    ],
  },
  download: {
    title: 'Natif sur mobile et ordinateur.',
    currentBadge: 'Plateforme actuelle',
    appStoreAction: 'App Store',
    releasesAction: 'Versions GitHub',
    sourceAction: 'Compiler depuis les sources',
    cliPrompt: '# Compiler la CLI Rust (mosaic_it)',
    appPrompt: '# Lancer l’application Flutter depuis les sources',
    copy: 'Copier',
    copied: 'Copié',
    platforms: {
      ios: { name: 'iOS', meta: 'App Store · IPA · ONNX' },
      macos: { name: 'macOS', meta: 'App Store · DMG · Apple Silicon' },
      android: { name: 'Android', meta: 'APK · LiteRT · Zéro permission en release' },
      linux: { name: 'Linux', meta: 'App bureau (tar.gz) & mosaic_it CLI' },
      windows: { name: 'Windows', meta: 'App bureau (ZIP) & mosaic_it CLI' },
    },
  },
  cta: {
    title: 'Open source sous AGPL-3.0.',
    feedbackAction: 'Ouvrir les retours web',
    releasesAction: 'Versions GitHub',
    githubAction: 'Voir le code source',
  },
  more: {
    title: 'Plus d’apps par lollipopkit.',
    apps: [
      {
        title: 'ServerBox',
        tag: 'iOS · Android · macOS · Linux · Windows',
        description:
          'Suivi de serveurs, terminal SSH tactile, SFTP, Docker, systemd et outils S.M.A.R.T. réunis dans un espace natif.',
        action: 'serverbox.lollipopkit.com',
        href: 'https://serverbox.lollipopkit.com',
      },
      {
        title: 'MFuse',
        tag: 'macOS · File Provider',
        description:
          'Montez SFTP, S3, WebDAV et vos stockages distants dans le Finder macOS via Apple File Provider, sans extension noyau.',
        action: 'mfuse.lollipopkit.com',
        href: 'https://mfuse.lollipopkit.com',
      },
      {
        title: 'LLMBox',
        tag: 'iOS · Android · macOS · Linux · Windows',
        description:
          'Client natif pour OpenAI et les API LLM compatibles, avec historique local, appels d’outils et points de terminaison personnalisés.',
        action: 'GitHub',
        href: 'https://github.com/lollipopkit/llmbox',
      },
    ],
  },
  footer: {
    features: 'Fonctionnalités',
    privacy: 'Confidentialité',
    download: 'Télécharger',
    docs: 'Docs',
    feedback: 'Retours',
    releases: 'Versions',
    license: 'AGPL-3.0',
  },
};
