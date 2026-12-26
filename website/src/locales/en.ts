import type { Copy } from './types';

export const en: Copy = {
  meta: {
    lang: 'en',
    dir: 'ltr',
    title: 'MosaicIt — On-device privacy redaction',
    description:
      'Detect and redact private information in screenshots and photos completely offline. No OCR, no network requests, and no photo-library read permissions.',
  },
  nav: {
    screenshots: 'Screenshots',
    features: 'Features',
    privacy: 'Privacy',
    download: 'Download',
    docs: 'Docs',
    feedback: 'Feedback',
    github: 'GitHub',
    languageLabel: 'Language',
    cta: 'Download',
  },
  hero: {
    titlePrefix: 'Redact private info,',
    titleSuffix: 'completely offline.',
    subtitle:
      'MosaicIt detects names, phone numbers, addresses, financial figures, IDs, QR codes, and faces on device—without OCR, without network code, and without reading your photo library.',
    primaryAction: 'Download MosaicIt',
    feedbackAction: 'Web Feedback',
    githubAction: 'GitHub',
  },
  features: {
    title: 'Built for fast, verifiable redaction.',
    cards: [
      {
        tag: 'MosaicIt 0.10.0',
        title: 'Fast, Low-Power ANE / GPU Detection',
        description:
          'Bundled compact FP16 weights run on Apple Neural Engine (ANE / NPU via CoreML) and Android mobile GPU (LiteRT) for millisecond, battery-friendly inference—detecting 18 PII classes plus YuNet faces directly without OCR or dictionary/regex matching.',
      },
      {
        tag: '5 Styles',
        title: 'Non-Reversible Pixel Overwrite',
        description:
          'Choose Solid, Surround, Blocks, Tinted, or Noise. None reads pixels inside the redacted box, preventing de-pixelation or de-blurring recovery.',
      },
      {
        tag: 'Self-Check',
        title: 'Re-Scan Before Export',
        description:
          'Before saving or sharing, MosaicIt can re-run the detector on the redacted output to surface any remaining unmasked regions.',
      },
      {
        tag: 'Batch & Adaptive',
        title: 'Batch Redaction & Local Learning',
        description:
          'Open multiple screenshots at once, run Find Similar across the batch, and let on-device preference learning adapt thresholds to your choices.',
      },
      {
        tag: 'Direct Editor',
        title: 'Hold-to-Peek, Copy & OS Share',
        description:
          'Launches directly into the editor. Hold the eye badge to compare against the original, copy directly to clipboard, or accept files via Share, Open With, and drag-and-drop.',
      },
      {
        tag: 'Rust Core + CLI',
        title: 'Scriptable mosaic_it CLI',
        description:
          'Shared MosaicIt engine powers both the Flutter app and a standalone CLI for batch redaction and BLAKE3 model verification.',
      },
    ],
    classesTitle: '19 supported classes',
  },
  privacy: {
    title: 'Zero network. Zero photo-library read access.',
    factors: [
      {
        tag: 'Offline Binary',
        title: 'No Networking Code in the App',
        description:
          'The app ships with bundled model weights and contains no HTTP client, analytics SDK, crash reporter, or network entitlements. CI verifies zero network dependencies on every build.',
      },
      {
        tag: 'System Picker Only',
        title: 'No Photo-Library Read Permission',
        description:
          'iOS uses the out-of-process PHPickerViewController and write-only .addOnly saves. Android uses the system Photo Picker and strips transitive permissions from release manifests.',
      },
    ],
    tableColArea: 'Boundary',
    tableColDetail: 'Implementation',
    rows: [
      {
        area: 'Image processing',
        detail:
          'Detection, EXIF orientation handling, and pixel redaction execute locally in Rust via FFI.',
      },
      {
        area: 'Redaction irreversibility',
        detail:
          'Solid, Blocks, and Noise ignore source pixels completely. Surround and Tinted sample only a 4 px ring outside the box.',
      },
      {
        area: 'Optional detection feedback',
        detail:
          'Submitting missed or false-positive cases opens mosaic.lollipopkit.com/feedback in your system browser via a URL #fragment that never hits HTTP GET logs and is stripped via history.replaceState.',
      },
      {
        area: 'Reproducible open source',
        detail:
          'App, Rust core, feedback worker, and released model weights are published under AGPL-3.0 with BLAKE3 checksums.',
      },
    ],
  },
  download: {
    title: 'Native across mobile and desktop.',
    currentBadge: 'Current platform',
    appStoreAction: 'App Store',
    releasesAction: 'GitHub Releases',
    sourceAction: 'Build from source',
    cliPrompt: '# Build the Rust CLI (mosaic_it)',
    appPrompt: '# Run the Flutter app from source',
    copy: 'Copy',
    copied: 'Copied',
    platforms: {
      ios: { name: 'iOS', meta: 'App Store · IPA · ONNX' },
      macos: { name: 'macOS', meta: 'App Store · DMG · Apple Silicon' },
      android: { name: 'Android', meta: 'APK · LiteRT · Zero release permissions' },
      linux: { name: 'Linux', meta: 'Desktop app (tar.gz) & mosaic_it CLI' },
      windows: { name: 'Windows', meta: 'Desktop app (ZIP) & mosaic_it CLI' },
    },
  },
  cta: {
    title: 'Open source under AGPL-3.0.',
    feedbackAction: 'Open Web Feedback',
    releasesAction: 'GitHub Releases',
    githubAction: 'View Source',
  },
  more: {
    title: 'More from lollipopkit.',
    apps: [
      {
        title: 'ServerBox',
        tag: 'iOS · Android · macOS · Linux · Windows',
        description:
          'Server status monitoring, touch-ready SSH terminal, SFTP, Docker, systemd, and S.M.A.R.T. tools in one native workspace.',
        action: 'serverbox.lollipopkit.com',
        href: 'https://serverbox.lollipopkit.com',
      },
      {
        title: 'MFuse',
        tag: 'macOS · File Provider',
        description:
          'Mount SFTP, S3, WebDAV, and remote storage inside macOS Finder via Apple File Provider without kernel extensions.',
        action: 'mfuse.lollipopkit.com',
        href: 'https://mfuse.lollipopkit.com',
      },
      {
        title: 'LLMBox',
        tag: 'iOS · Android · macOS · Linux · Windows',
        description:
          'Native client for OpenAI and compatible LLM APIs with local-first chat history, tool calling, and custom endpoints.',
        action: 'GitHub',
        href: 'https://github.com/lollipopkit/llmbox',
      },
    ],
  },
  footer: {
    features: 'Features',
    privacy: 'Privacy',
    download: 'Download',
    docs: 'Docs',
    feedback: 'Feedback',
    releases: 'Releases',
    license: 'AGPL-3.0',
  },
};
