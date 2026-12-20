---
trigger: glob
globs: src/**
---

# Frontend Rules (`src/**`)

## Stack & IPC
- Stack is **React 19 + Vite + TypeScript + Tailwind CSS** (do not introduce Svelte or other frameworks).
- Communicate with the Rust backend exclusively via `@tauri-apps/api/core` `invoke` and `@tauri-apps/api/event` `listen` — never use `fetch()` or `XMLHttpRequest` to talk to Tauri.
- Never hardcode filesystem paths; all paths come from Tauri IPC responses.
- For files larger than 8 MB, always use the chunked `readFileBytes` helper (`src/utils/readFileBytes.ts`) listening to `file-chunk` / `file-chunk-done` events rather than a single monolithic IPC return.

## Viewer & Rendering Security
- **Markdown (`MarkdownEditor.tsx`):** Always sanitize rendered HTML with strict `DOMPurify` settings (blocking dangerous tags, attributes, and `javascript:`/`vbscript:`/`file:` URIs).
- **PDF (`PdfViewer.tsx`):** Keep `isEvalSupported: false` and `enableXfa: false` in PDF.js `DocumentInitParameters` (do not use invalid `disableScripting` property).

## Testing & Build Gates
- Mock `@tauri-apps/api/core` and `@tauri-apps/api/event` in Vitest tests (`vi.mock(...)`).
- Before finishing any frontend change, both gates must pass cleanly:
```bash
npm run test -- --run
npm run build
```
