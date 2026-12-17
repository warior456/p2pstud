import ts from 'typescript';
import { describe, expect, it } from 'vitest';

const REPO_ROOT = ts.sys.getCurrentDirectory().replace(/\\/g, '/').replace(/\/+$/, '');
const SRC_DIR = `${REPO_ROOT}/src`;
const TAURI_SRC_DIR = `${REPO_ROOT}/src-tauri/src`;
const TAURI_LIB_RS = `${TAURI_SRC_DIR}/lib.rs`;
const TAURI_COMMANDS_DIR = `${TAURI_SRC_DIR}/commands`;
const TAURI_STORAGE_CMDS_RS = `${TAURI_COMMANDS_DIR}/storage_cmds.rs`;
const TS_TYPES_FILE = `${SRC_DIR}/types.ts`;

function readTextFile(filePath: string): string {
  const content = ts.sys.readFile(filePath, 'utf8');
  if (content === undefined) {
    throw new Error(`Failed to read file: ${filePath}`);
  }
  return content;
}

function toRelativePath(filePath: string): string {
  const normalized = filePath.replace(/\\/g, '/');
  const prefix = `${REPO_ROOT.replace(/\\/g, '/')}/`;
  return normalized.startsWith(prefix) ? normalized.slice(prefix.length) : normalized;
}

/**
 * Explicit allowlist for dynamic (non-literal) `invoke(...)` call sites, keyed by
 * `<relative-file>:<line>`. Keep empty unless a dynamic command dispatch is
 * intentionally introduced, so coverage gaps remain visible.
 */
const DYNAMIC_INVOKE_ALLOWLIST = new Set<string>([]);

/**
 * Explicit allowlist for event channels that are intentionally emitted or
 * listened to externally (e.g. Tauri built-in window/webview events).
 */
const EXTERNAL_EVENT_ALLOWLIST = new Set<string>([]);

interface InvokeCall {
  file: string;
  line: number;
  command: string | null;
  keys: string[];
  hasSpreadArgs: boolean;
}

interface EventRef {
  event: string;
  file: string;
  line: number;
}

interface RustCommandDef {
  name: string;
  file: string;
  params: Set<string>;
}

/**
 * Convert a Rust `snake_case` identifier to Tauri v2's default `camelCase` IPC key.
 */
function snakeToCamel(ident: string): string {
  const cleaned = ident.replace(/^_+/, '');
  return cleaned.replace(/_([a-zA-Z0-9])/g, (_, ch: string) => ch.toUpperCase());
}

/**
 * Recursively collect files with the given extensions under `dir`.
 */
function walkFiles(
  dir: string,
  extensions: string[],
  predicate: (fullPath: string) => boolean = () => true
): string[] {
  return ts.sys
    .readDirectory(dir, extensions)
    .filter(predicate)
    .sort();
}

/**
 * Strip Rust `//` line comments and nested block comments while preserving
 * newlines (so line numbers stay accurate) and respecting string literals.
 */
function stripRustComments(source: string): string {
  let out = '';
  let i = 0;
  const len = source.length;

  while (i < len) {
    const ch = source[i];
    const next = source[i + 1];

    // Raw string literals: r"...", r#"..."#, br#"..."#
    if (
      (ch === 'r' || (ch === 'b' && next === 'r')) &&
      (i === 0 || !/[a-zA-Z0-9_]/.test(source[i - 1]))
    ) {
      let j = ch === 'b' ? i + 2 : i + 1;
      let hashes = 0;
      while (j < len && source[j] === '#') {
        hashes++;
        j++;
      }
      if (j < len && source[j] === '"') {
        out += source.slice(i, j + 1);
        i = j + 1;
        while (i < len) {
          out += source[i];
          if (source[i] === '"') {
            let k = 0;
            while (k < hashes && i + 1 + k < len && source[i + 1 + k] === '#') {
              out += '#';
              k++;
            }
            i += 1 + k;
            if (k === hashes) break;
          } else {
            i++;
          }
        }
        continue;
      }
    }

    // Normal string literal
    if (ch === '"') {
      out += ch;
      i++;
      while (i < len) {
        const c = source[i];
        out += c;
        if (c === '\\' && i + 1 < len) {
          out += source[i + 1];
          i += 2;
        } else if (c === '"') {
          i++;
          break;
        } else {
          i++;
        }
      }
      continue;
    }

    // Line comment
    if (ch === '/' && next === '/') {
      while (i < len && source[i] !== '\n') {
        i++;
      }
      continue;
    }

    // Block comment (Rust supports nesting)
    if (ch === '/' && next === '*') {
      let depth = 1;
      i += 2;
      while (i < len && depth > 0) {
        if (source[i] === '/' && source[i + 1] === '*') {
          depth++;
          i += 2;
        } else if (source[i] === '*' && source[i + 1] === '/') {
          depth--;
          i += 2;
        } else {
          if (source[i] === '\n') out += '\n';
          i++;
        }
      }
      continue;
    }

    out += ch;
    i++;
  }

  return out;
}

/**
 * Truncate a Rust file before `#[cfg(test)]` so unit-test-only code is excluded
 * from production IPC contract checks.
 */
function stripRustTestSection(source: string): string {
  const match = /\n\s*#\[cfg\(test\)\]/.exec(source);
  return match ? source.slice(0, match.index) : source;
}

/**
 * Extract all command names registered inside `tauri::generate_handler![...]`
 * in `src-tauri/src/lib.rs`.
 */
function parseRegisteredRustCommands(libRsContent: string): Set<string> {
  const cleaned = stripRustComments(libRsContent);
  const marker = 'tauri::generate_handler![';
  const start = cleaned.indexOf(marker);
  if (start === -1) {
    throw new Error('Could not locate tauri::generate_handler![...] in src-tauri/src/lib.rs');
  }

  let depth = 1;
  let idx = start + marker.length;
  while (idx < cleaned.length && depth > 0) {
    if (cleaned[idx] === '[') depth++;
    else if (cleaned[idx] === ']') depth--;
    idx++;
  }

  const body = cleaned.slice(start + marker.length, idx - 1);
  const commands = new Set<string>();
  for (const entry of body.split(',')) {
    const trimmed = entry.trim();
    if (!trimmed) continue;
    const segments = trimmed.split('::');
    const name = segments[segments.length - 1].trim();
    if (name) commands.add(name);
  }
  return commands;
}

/**
 * Split a Rust parameter list on top-level commas while respecting nested
 * `<>`, `()`, `[]`, and `{}` delimiters.
 */
function splitTopLevelCommas(input: string): string[] {
  const parts: string[] = [];
  let current = '';
  let angle = 0;
  let paren = 0;
  let bracket = 0;
  let brace = 0;

  for (let i = 0; i < input.length; i++) {
    const ch = input[i];
    if (ch === '<') angle++;
    else if (ch === '>' && angle > 0) angle--;
    else if (ch === '(') paren++;
    else if (ch === ')' && paren > 0) paren--;
    else if (ch === '[') bracket++;
    else if (ch === ']' && bracket > 0) bracket--;
    else if (ch === '{') brace++;
    else if (ch === '}' && brace > 0) brace--;

    if (ch === ',' && angle === 0 && paren === 0 && bracket === 0 && brace === 0) {
      parts.push(current.trim());
      current = '';
    } else {
      current += ch;
    }
  }
  if (current.trim()) {
    parts.push(current.trim());
  }
  return parts;
}

/**
 * Return true if the Rust parameter type is automatically injected by Tauri
 * rather than supplied by the frontend `invoke` payload.
 */
function isTauriInjectedType(rawType: string): boolean {
  const normalized = rawType.replace(/\s+/g, '');
  const injectedRoots = [
    'State<',
    'AppHandle',
    'Window',
    'WebviewWindow',
    'Request',
    'Channel',
  ];
  // Strip optional leading `&`, `'lifetime`, `mut`, and module path prefixes (`tauri::`, `tauri::ipc::`).
  const withoutRef = normalized.replace(/^&(?:'[a-zA-Z_]+)?(?:mut)?/, '');
  const lastSegment = withoutRef.replace(/^(?:[a-zA-Z_][a-zA-Z0-9_]*::)+/, '');
  return injectedRoots.some((root) => lastSegment.startsWith(root));
}

/**
 * Parse all `#[tauri::command]` definitions from Rust command files.
 */
function parseRustCommandDefs(commandFiles: string[]): Map<string, RustCommandDef> {
  const defs = new Map<string, RustCommandDef>();

  for (const file of commandFiles) {
    const relFile = toRelativePath(file);
    const cleaned = stripRustTestSection(stripRustComments(readTextFile(file)));

    const attrRegex = /#\[tauri::command(?:\(([^)]*)\))?\]/g;
    let attrMatch: RegExpExecArray | null;

    while ((attrMatch = attrRegex.exec(cleaned)) !== null) {
      const attrArgs = attrMatch[1] ?? '';
      const keepSnakeCase = /rename_all\s*=\s*"snake_case"/.test(attrArgs);

      let cursor = attrMatch.index + attrMatch[0].length;
      // Skip whitespace and any intervening attributes such as #[allow(...)]
      while (cursor < cleaned.length) {
        while (cursor < cleaned.length && /\s/.test(cleaned[cursor])) cursor++;
        if (cleaned[cursor] === '#' && cleaned[cursor + 1] === '[') {
          let depth = 1;
          cursor += 2;
          while (cursor < cleaned.length && depth > 0) {
            if (cleaned[cursor] === '[') depth++;
            else if (cleaned[cursor] === ']') depth--;
            cursor++;
          }
          continue;
        }
        break;
      }

      const tail = cleaned.slice(cursor);
      const fnMatch =
        /^(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*(?:<[^>]*>)?\s*\(/.exec(
          tail
        );
      if (!fnMatch) continue;

      const fnName = fnMatch[1];
      const paramsStart = cursor + fnMatch[0].length;
      let depth = 1;
      let idx = paramsStart;
      while (idx < cleaned.length && depth > 0) {
        if (cleaned[idx] === '(') depth++;
        else if (cleaned[idx] === ')') depth--;
        idx++;
      }

      const rawParams = cleaned.slice(paramsStart, idx - 1);
      const params = new Set<string>();

      for (const part of splitTopLevelCommas(rawParams)) {
        if (!part) continue;
        // Strip parameter-level attributes like #[allow(unused)]
        const withoutAttr = part.replace(/^#\[[^\]]*\]\s*/g, '');
        const colonIdx = withoutAttr.indexOf(':');
        if (colonIdx === -1) continue;

        const paramName = withoutAttr
          .slice(0, colonIdx)
          .replace(/\bmut\b/g, '')
          .trim();
        const paramType = withoutAttr.slice(colonIdx + 1).trim();

        if (!paramName || isTauriInjectedType(paramType)) continue;
        params.add(keepSnakeCase ? paramName.replace(/^_+/, '') : snakeToCamel(paramName));
      }

      defs.set(fnName, { name: fnName, file: relFile, params });
    }
  }

  return defs;
}

/**
 * Parse all `.emit("event-name", ...)` / `.emit_to(...)` / `.emit_filter(...)`
 * calls across `src-tauri/src/`.
 */
function parseRustEmittedEvents(rustFiles: string[]): EventRef[] {
  const refs: EventRef[] = [];
  const emitRegex = /\.emit(?:_filter)?\(\s*"([^"]+)"|\.emit_to\(\s*[^,]+,\s*"([^"]+)"/g;

  for (const file of rustFiles) {
    const relFile = toRelativePath(file);
    const cleaned = stripRustTestSection(stripRustComments(readTextFile(file)));

    let match: RegExpExecArray | null;
    while ((match = emitRegex.exec(cleaned)) !== null) {
      const event = match[1] ?? match[2];
      if (!event) continue;
      const line = cleaned.slice(0, match.index).split('\n').length;
      refs.push({ event, file: relFile, line });
    }
  }

  return refs;
}

/**
 * Parse Rust `pub struct AppSettings { ... }` field names from `storage_cmds.rs`.
 */
function parseRustAppSettingsFields(storageCmdsContent: string): Set<string> {
  const cleaned = stripRustComments(storageCmdsContent);
  const structMatch = /pub\s+struct\s+AppSettings\s*\{/.exec(cleaned);
  if (!structMatch) {
    throw new Error('Could not locate `pub struct AppSettings` in storage_cmds.rs');
  }

  const start = structMatch.index + structMatch[0].length;
  let depth = 1;
  let idx = start;
  while (idx < cleaned.length && depth > 0) {
    if (cleaned[idx] === '{') depth++;
    else if (cleaned[idx] === '}') depth--;
    idx++;
  }

  const body = cleaned.slice(start, idx - 1);
  const fields = new Set<string>();
  const fieldRegex = /(?:^|,|\n)\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?([a-zA-Z_][a-zA-Z0-9_]*)\s*:/g;
  let match: RegExpExecArray | null;
  while ((match = fieldRegex.exec(body)) !== null) {
    fields.add(match[1]);
  }
  return fields;
}

/**
 * Parse frontend `invoke(...)` and `listen(...)` calls using the TypeScript AST.
 */
function parseFrontendIpcUsage(tsFiles: string[]): {
  invokes: InvokeCall[];
  listens: EventRef[];
  dynamicListens: { file: string; line: number }[];
} {
  const invokes: InvokeCall[] = [];
  const listens: EventRef[] = [];
  const dynamicListens: { file: string; line: number }[] = [];

  for (const file of tsFiles) {
    const relFile = toRelativePath(file);
    const content = readTextFile(file);
    const sourceFile = ts.createSourceFile(
      file,
      content,
      ts.ScriptTarget.Latest,
      true,
      file.endsWith('.tsx') ? ts.ScriptKind.TSX : ts.ScriptKind.TS
    );

    const invokeAliases = new Set<string>();
    const listenAliases = new Set<string>();

    // Collect local identifiers imported from @tauri-apps/api/core and @tauri-apps/api/event
    for (const stmt of sourceFile.statements) {
      if (!ts.isImportDeclaration(stmt) || !ts.isStringLiteral(stmt.moduleSpecifier)) continue;
      const mod = stmt.moduleSpecifier.text;
      const bindings = stmt.importClause?.namedBindings;
      if (!bindings || !ts.isNamedImports(bindings)) continue;

      for (const spec of bindings.elements) {
        const importedName = spec.propertyName?.text ?? spec.name.text;
        const localName = spec.name.text;
        if (mod === '@tauri-apps/api/core' && importedName === 'invoke') {
          invokeAliases.add(localName);
        }
        if (mod === '@tauri-apps/api/event' && importedName === 'listen') {
          listenAliases.add(localName);
        }
      }
    }

    if (invokeAliases.size === 0 && listenAliases.size === 0) continue;

    const visit = (node: ts.Node) => {
      if (ts.isCallExpression(node) && ts.isIdentifier(node.expression)) {
        const callee = node.expression.text;
        const line = sourceFile.getLineAndCharacterOfPosition(node.getStart(sourceFile)).line + 1;

        if (invokeAliases.has(callee)) {
          const arg0 = node.arguments[0];
          const command =
            arg0 && (ts.isStringLiteral(arg0) || ts.isNoSubstitutionTemplateLiteral(arg0))
              ? arg0.text
              : null;

          const keys: string[] = [];
          let hasSpreadArgs = false;
          const arg1 = node.arguments[1];
          if (arg1 && ts.isObjectLiteralExpression(arg1)) {
            for (const prop of arg1.properties) {
              if (ts.isPropertyAssignment(prop)) {
                if (ts.isIdentifier(prop.name) || ts.isStringLiteral(prop.name)) {
                  keys.push(prop.name.text);
                }
              } else if (ts.isShorthandPropertyAssignment(prop)) {
                keys.push(prop.name.text);
              } else if (ts.isSpreadAssignment(prop)) {
                hasSpreadArgs = true;
              }
            }
          }

          invokes.push({ file: relFile, line, command, keys, hasSpreadArgs });
        }

        if (listenAliases.has(callee)) {
          const arg0 = node.arguments[0];
          if (arg0 && (ts.isStringLiteral(arg0) || ts.isNoSubstitutionTemplateLiteral(arg0))) {
            listens.push({ event: arg0.text, file: relFile, line });
          } else {
            dynamicListens.push({ file: relFile, line });
          }
        }
      }

      ts.forEachChild(node, visit);
    };

    visit(sourceFile);
  }

  return { invokes, listens, dynamicListens };
}

/**
 * Parse TypeScript `export interface AppSettings { ... }` field names from `src/types.ts`.
 */
function parseTsAppSettingsFields(tsTypesContent: string): Set<string> {
  const sourceFile = ts.createSourceFile(
    TS_TYPES_FILE,
    tsTypesContent,
    ts.ScriptTarget.Latest,
    true,
    ts.ScriptKind.TS
  );

  const fields = new Set<string>();
  let found = false;

  for (const stmt of sourceFile.statements) {
    if (ts.isInterfaceDeclaration(stmt) && stmt.name.text === 'AppSettings') {
      found = true;
      for (const member of stmt.members) {
        if (ts.isPropertySignature(member) && member.name) {
          if (ts.isIdentifier(member.name) || ts.isStringLiteral(member.name)) {
            fields.add(member.name.text);
          }
        }
      }
    }
  }

  if (!found) {
    throw new Error('Could not locate `interface AppSettings` in src/types.ts');
  }
  return fields;
}

describe('Static Tauri IPC Contract', () => {
  const frontendSourceFiles = walkFiles(
    SRC_DIR,
    ['.ts', '.tsx'],
    (full) => {
      const normalized = full.replace(/\\/g, '/');
      return !normalized.includes('/__tests__/') && !normalized.endsWith('/test-setup.ts');
    }
  );
  const rustCommandFiles = walkFiles(TAURI_COMMANDS_DIR, ['.rs']);
  const allRustFiles = walkFiles(TAURI_SRC_DIR, ['.rs']);

  const registeredCommands = parseRegisteredRustCommands(readTextFile(TAURI_LIB_RS));
  const rustCommandDefs = parseRustCommandDefs(rustCommandFiles);
  const rustEmittedEvents = parseRustEmittedEvents(allRustFiles);
  const { invokes, listens, dynamicListens } = parseFrontendIpcUsage(frontendSourceFiles);

  it('extracts all registered Rust commands and frontend invoke calls', () => {
    expect(registeredCommands.size).toBeGreaterThanOrEqual(90);
    expect(invokes.length).toBeGreaterThanOrEqual(100);

    const missingCommandDefs = [...registeredCommands].filter((cmd) => !rustCommandDefs.has(cmd));
    expect(
      missingCommandDefs,
      `Commands in generate_handler! missing parsed #[tauri::command] definitions: ${missingCommandDefs.join(', ')}`
    ).toEqual([]);
  });

  it('verifies every frontend invoke() targets a registered Rust command', () => {
    const violations: string[] = [];

    for (const call of invokes) {
      const loc = `${call.file}:${call.line}`;
      if (call.command === null) {
        if (!DYNAMIC_INVOKE_ALLOWLIST.has(loc)) {
          violations.push(
            `${loc} uses a dynamic invoke() command name not listed in DYNAMIC_INVOKE_ALLOWLIST`
          );
        }
        continue;
      }

      if (!registeredCommands.has(call.command)) {
        violations.push(
          `${loc} invokes unregistered command "${call.command}" (not in src-tauri/src/lib.rs generate_handler!)`
        );
      }
    }

    expect(violations, violations.join('\n')).toEqual([]);
  });

  it('verifies every frontend invoke() object parameter key matches the Rust command signature', () => {
    const violations: string[] = [];

    for (const call of invokes) {
      if (!call.command) continue;
      const def = rustCommandDefs.get(call.command);
      if (!def) continue;

      const loc = `${call.file}:${call.line}`;
      if (call.hasSpreadArgs && !DYNAMIC_INVOKE_ALLOWLIST.has(loc)) {
        violations.push(
          `${loc} passes spread arguments to "${call.command}" (add to DYNAMIC_INVOKE_ALLOWLIST if intentional)`
        );
      }

      for (const key of call.keys) {
        if (!def.params.has(key)) {
          const allowed = [...def.params].sort().join(', ') || '(none)';
          violations.push(
            `${loc} passes unknown parameter "${key}" to command "${call.command}" (${def.file}); expected one of: [${allowed}]`
          );
        }
      }
    }

    expect(violations, violations.join('\n')).toEqual([]);
  });

  it('verifies bidirectional parity between frontend listen() and Rust .emit() event channels', () => {
    expect(
      dynamicListens,
      `Dynamic listen() calls found: ${dynamicListens.map((d) => `${d.file}:${d.line}`).join(', ')}`
    ).toEqual([]);

    const emittedByEvent = new Map<string, EventRef[]>();
    for (const ref of rustEmittedEvents) {
      const list = emittedByEvent.get(ref.event) ?? [];
      list.push(ref);
      emittedByEvent.set(ref.event, list);
    }

    const listenedByEvent = new Map<string, EventRef[]>();
    for (const ref of listens) {
      const list = listenedByEvent.get(ref.event) ?? [];
      list.push(ref);
      listenedByEvent.set(ref.event, list);
    }

    const violations: string[] = [];

    for (const [event, refs] of listenedByEvent.entries()) {
      if (EXTERNAL_EVENT_ALLOWLIST.has(event)) continue;
      if (!emittedByEvent.has(event)) {
        const locs = refs.map((r) => `${r.file}:${r.line}`).join(', ');
        violations.push(
          `Orphaned frontend listen("${event}") at ${locs} — no matching Rust .emit("${event}", ...) found`
        );
      }
    }

    for (const [event, refs] of emittedByEvent.entries()) {
      if (EXTERNAL_EVENT_ALLOWLIST.has(event)) continue;
      if (!listenedByEvent.has(event)) {
        const locs = refs.map((r) => `${r.file}:${r.line}`).join(', ');
        violations.push(
          `Orphaned Rust .emit("${event}") at ${locs} — no matching frontend listen("${event}", ...) found`
        );
      }
    }

    expect(violations, violations.join('\n')).toEqual([]);
  });

  it('verifies Rust and TypeScript AppSettings define identical field sets', () => {
    const rustFields = parseRustAppSettingsFields(readTextFile(TAURI_STORAGE_CMDS_RS));
    const tsFields = parseTsAppSettingsFields(readTextFile(TS_TYPES_FILE));

    const onlyInTs = [...tsFields].filter((f) => !rustFields.has(f)).sort();
    const onlyInRust = [...rustFields].filter((f) => !tsFields.has(f)).sort();

    expect(
      { onlyInTs, onlyInRust },
      `AppSettings field mismatch — only in src/types.ts: [${onlyInTs.join(', ')}]; only in storage_cmds.rs: [${onlyInRust.join(', ')}]`
    ).toEqual({ onlyInTs: [], onlyInRust: [] });
  });

  it('enforces single canonical set_cache_limit parameter schema (bytes, fullMirror)', () => {
    const setCacheLimitDef = rustCommandDefs.get('set_cache_limit');
    expect(setCacheLimitDef).toBeDefined();
    expect([...(setCacheLimitDef?.params ?? [])].sort()).toEqual(['bytes', 'fullMirror']);

    const cacheLimitInvokes = invokes.filter((c) => c.command === 'set_cache_limit');
    expect(cacheLimitInvokes.length).toBeGreaterThanOrEqual(3);
    for (const call of cacheLimitInvokes) {
      expect(call.keys.includes('limitBytes')).toBe(false);
      expect(call.keys.includes('bytes')).toBe(true);
    }
  });
});
