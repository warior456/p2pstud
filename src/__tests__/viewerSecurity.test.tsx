import { describe, it, expect } from 'vitest';
import { render, fireEvent } from '@testing-library/react';
import {
  MarkdownEditor,
  sanitizeMarkdownHtml,
  isDangerousLinkHref,
  MAX_MARKDOWN_PREVIEW_CHARS,
} from '../components/Viewers/MarkdownEditor';
import {
  computeClampedPdfScale,
  MAX_PDF_CANVAS_AREA,
  MAX_PDF_CANVAS_DIM,
} from '../components/Viewers/PdfViewer';

describe('Track 3: MarkdownEditor XSS & URI hardening', () => {
  it('strips dangerous tags, inline styles, event handlers, and non-http(s) URIs', () => {
    const hostileMarkdown = [
      '<script>alert(1)</script>',
      '<style>body { display: none; }</style>',
      '<iframe src="https://evil.example"></iframe>',
      '<object data="https://evil.example/a.swf"></object>',
      '<embed src="https://evil.example/a.swf">',
      '<form action="https://evil.example"><input name="x"></form>',
      '<p style="position:fixed;inset:0" onload="alert(1)" onerror="alert(2)">styled</p>',
      '[js](javascript:alert(1))',
      '[data](data:text/html,<script>alert(1)</script>)',
      '[file](file:///C:/Windows/win.ini)',
      '[vbs](vbscript:msgbox(1))',
      '[proto](//evil.example/phish)',
      '[mail](mailto:victim@example.com)',
      '[ok](https://example.org/docs)',
    ].join('\n\n');

    const html = sanitizeMarkdownHtml(hostileMarkdown);
    expect(html).not.toMatch(/<script|<style|<iframe|<object|<embed|<form|<input/i);
    expect(html).not.toMatch(/style=|onload=|onerror=/i);
    expect(html).not.toMatch(/javascript:|data:|file:|vbscript:|mailto:|href="\/\//i);
    expect(html).toContain('href="https://example.org/docs"');
  });

  it('truncates oversized markdown inputs to prevent synchronous parsing DoS', () => {
    const huge = 'a'.repeat(MAX_MARKDOWN_PREVIEW_CHARS + 50_000);
    const html = sanitizeMarkdownHtml(huge);
    expect(html).toContain('Preview truncated for performance');
  });

  it('blocks click, auxclick, and contextmenu on preview links', () => {
    const { container } = render(
      <MarkdownEditor initialContent="[external](https://example.org/course)" />
    );
    const link = container.querySelector('a');
    expect(link).not.toBeNull();

    const clickEv = new MouseEvent('click', { bubbles: true, cancelable: true });
    expect(fireEvent(link!, clickEv)).toBe(false);

    const auxEv = new MouseEvent('auxclick', { bubbles: true, cancelable: true, button: 1 });
    expect(fireEvent(link!, auxEv)).toBe(false);

    const ctxEv = new MouseEvent('contextmenu', { bubbles: true, cancelable: true });
    expect(fireEvent(link!, ctxEv)).toBe(false);
  });

  it('classifies dangerous URI schemes accurately', () => {
    expect(isDangerousLinkHref('javascript:alert(1)')).toBe(true);
    expect(isDangerousLinkHref('data:text/html,hi')).toBe(true);
    expect(isDangerousLinkHref('file:///etc/passwd')).toBe(true);
    expect(isDangerousLinkHref('vbscript:msgbox(1)')).toBe(true);
    expect(isDangerousLinkHref('//evil.example')).toBe(true);
    expect(isDangerousLinkHref('https://example.org')).toBe(false);
    expect(isDangerousLinkHref('http://example.org')).toBe(false);
  });
});

describe('Track 3: PdfViewer canvas dimension & OOM hardening', () => {
  it('caps oversized PDF MediaBox dimensions to <= 4096 and <= 16M pixels', () => {
    const clamped = computeClampedPdfScale(50_000, 40_000, 1.2);
    expect(clamped).not.toBeNull();
    expect(clamped!.width).toBeLessThanOrEqual(MAX_PDF_CANVAS_DIM);
    expect(clamped!.height).toBeLessThanOrEqual(MAX_PDF_CANVAS_DIM);
    expect(clamped!.width * clamped!.height).toBeLessThanOrEqual(MAX_PDF_CANVAS_AREA);
  });

  it('rejects non-finite or non-positive PDF viewport dimensions', () => {
    expect(computeClampedPdfScale(0, 100, 1.0)).toBeNull();
    expect(computeClampedPdfScale(-50, 100, 1.0)).toBeNull();
    expect(computeClampedPdfScale(Number.POSITIVE_INFINITY, 100, 1.0)).toBeNull();
    expect(computeClampedPdfScale(Number.NaN, 100, 1.0)).toBeNull();
  });
});
