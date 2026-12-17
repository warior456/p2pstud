// @vitest-environment node
import { describe, it, expect } from 'vitest';
import { build as viteBuild } from 'vite';

describe('Vite production bundle startup verification', () => {
  it(
    'emits no modulepreload link for pdfjs in index.html and isolates pdfjs/viewers in async chunks',
    async () => {
      const output = await viteBuild({
        logLevel: 'silent',
        build: {
          write: false,
        },
      });

      const rollupOutput = Array.isArray(output) ? output[0] : output;
      if (!('output' in rollupOutput)) {
        throw new Error('Expected RollupOutput from Vite build');
      }

      const indexHtmlAsset = rollupOutput.output.find(
        (item) => item.type === 'asset' && item.fileName === 'index.html'
      );
      expect(indexHtmlAsset).toBeDefined();

      const indexHtml =
        indexHtmlAsset && indexHtmlAsset.type === 'asset'
          ? String(indexHtmlAsset.source)
          : '';

      // Must NOT eagerly preload pdfjs or viewer chunks in index.html
      expect(indexHtml).not.toMatch(/rel="modulepreload"[^>]*pdfjs/i);
      expect(indexHtml).not.toMatch(/pdfjs-[^"]+\.js/i);
      expect(indexHtml).not.toMatch(/PdfViewer-[^"]+\.js/i);
      expect(indexHtml).not.toMatch(/MarkdownEditor-[^"]+\.js/i);

      const chunks = rollupOutput.output.filter((item) => item.type === 'chunk');
      const entryChunk = chunks.find((c) => c.type === 'chunk' && c.isEntry);
      const pdfjsChunk = chunks.find(
        (c) => c.type === 'chunk' && /^assets\/pdfjs-.*\.js$/.test(c.fileName)
      );
      const pdfViewerChunk = chunks.find(
        (c) => c.type === 'chunk' && /^assets\/PdfViewer-.*\.js$/.test(c.fileName)
      );
      const markdownEditorChunk = chunks.find(
        (c) => c.type === 'chunk' && /^assets\/MarkdownEditor-.*\.js$/.test(c.fileName)
      );

      expect(entryChunk).toBeDefined();
      expect(pdfjsChunk).toBeDefined();
      expect(pdfViewerChunk).toBeDefined();
      expect(markdownEditorChunk).toBeDefined();

      // pdfjs worker setup must live in the lazy PdfViewer chunk, not the startup entry chunk
      if (entryChunk && entryChunk.type === 'chunk') {
        expect(entryChunk.code).not.toContain('GlobalWorkerOptions');
        expect(entryChunk.code).not.toContain('pdf.worker');
      }
      if (pdfViewerChunk && pdfViewerChunk.type === 'chunk') {
        expect(pdfViewerChunk.code).toContain('workerSrc');
        expect(pdfViewerChunk.code).toContain('pdf.worker');
      }
    },
    30_000
  );
});
