import { describe, it, expect } from 'vitest';
import { toCanonicalHexNodeId, isSameNodeId } from '../utils/nodeId';

const ZERO_HEX = '0'.repeat(64);
const ZERO_B32 = 'a'.repeat(52);

// 32-byte vector: 0x00, 0x01, ..., 0x1f
const SEQ_BYTES = Array.from({ length: 32 }, (_, i) => i);
const SEQ_HEX = SEQ_BYTES.map((b) => b.toString(16).padStart(2, '0')).join('');

// Encode 32 bytes to 52-char RFC4648 lowercase base32 (without padding)
function encodeRfc4648Base32(bytes: number[]): string {
  const alphabet = 'abcdefghijklmnopqrstuvwxyz234567';
  let buffer = 0;
  let bitsLeft = 0;
  let out = '';
  for (const b of bytes) {
    buffer = (buffer << 8) | b;
    bitsLeft += 8;
    while (bitsLeft >= 5) {
      bitsLeft -= 5;
      out += alphabet[(buffer >> bitsLeft) & 0x1f];
    }
  }
  if (bitsLeft > 0) {
    out += alphabet[(buffer << (5 - bitsLeft)) & 0x1f];
  }
  return out;
}

const SEQ_B32 = encodeRfc4648Base32(SEQ_BYTES);
const OTHER_HEX = 'f'.repeat(64);

describe('nodeId utilities', () => {
  describe('toCanonicalHexNodeId', () => {
    it('normalizes valid 64-character hex strings (case and whitespace)', () => {
      expect(toCanonicalHexNodeId(SEQ_HEX)).toBe(SEQ_HEX);
      expect(toCanonicalHexNodeId(`  ${SEQ_HEX.toUpperCase()}\n\t `)).toBe(SEQ_HEX);
      expect(toCanonicalHexNodeId(ZERO_HEX)).toBe(ZERO_HEX);
    });

    it('converts valid 52-character RFC4648 base32 strings into canonical 64-char hex', () => {
      expect(SEQ_B32).toHaveLength(52);
      expect(toCanonicalHexNodeId(ZERO_B32)).toBe(ZERO_HEX);
      expect(toCanonicalHexNodeId(SEQ_B32)).toBe(SEQ_HEX);
      expect(toCanonicalHexNodeId(`  ${SEQ_B32.toUpperCase()}  `)).toBe(SEQ_HEX);
    });

    it('returns null for null, undefined, empty, whitespace, and invalid inputs', () => {
      expect(toCanonicalHexNodeId(null)).toBeNull();
      expect(toCanonicalHexNodeId(undefined)).toBeNull();
      expect(toCanonicalHexNodeId('')).toBeNull();
      expect(toCanonicalHexNodeId('   \t\n ')).toBeNull();
      // Wrong lengths
      expect(toCanonicalHexNodeId('a'.repeat(63))).toBeNull();
      expect(toCanonicalHexNodeId('a'.repeat(65))).toBeNull();
      expect(toCanonicalHexNodeId('a'.repeat(51))).toBeNull();
      expect(toCanonicalHexNodeId('a'.repeat(53))).toBeNull();
      // Invalid characters in hex and base32
      expect(toCanonicalHexNodeId('g'.repeat(64))).toBeNull();
      expect(toCanonicalHexNodeId('0'.repeat(52))).toBeNull();
      expect(toCanonicalHexNodeId('1'.repeat(52))).toBeNull();
      expect(toCanonicalHexNodeId('8'.repeat(52))).toBeNull();
      expect(toCanonicalHexNodeId('9'.repeat(52))).toBeNull();
      expect(toCanonicalHexNodeId('not-a-valid-node-id')).toBeNull();
    });
  });

  describe('isSameNodeId', () => {
    it('matches identical encodings regardless of case and surrounding whitespace', () => {
      expect(isSameNodeId(SEQ_HEX, ` ${SEQ_HEX.toUpperCase()} `)).toBe(true);
      expect(isSameNodeId(SEQ_B32, `\t${SEQ_B32.toUpperCase()}\n`)).toBe(true);
    });

    it('matches equivalent hex and base32 representations of the same node ID', () => {
      expect(isSameNodeId(SEQ_HEX, SEQ_B32)).toBe(true);
      expect(isSameNodeId(SEQ_B32.toUpperCase(), ` ${SEQ_HEX.toUpperCase()} `)).toBe(true);
      expect(isSameNodeId(ZERO_HEX, ZERO_B32)).toBe(true);
    });

    it('returns false for different node IDs or missing values', () => {
      expect(isSameNodeId(SEQ_HEX, OTHER_HEX)).toBe(false);
      expect(isSameNodeId(SEQ_B32, OTHER_HEX)).toBe(false);
      expect(isSameNodeId(null, SEQ_HEX)).toBe(false);
      expect(isSameNodeId(SEQ_HEX, undefined)).toBe(false);
      expect(isSameNodeId('', SEQ_HEX)).toBe(false);
      expect(isSameNodeId(null, null)).toBe(false);
    });

    it('handles invalid strings consistently', () => {
      expect(isSameNodeId('invalid-a', 'invalid-b')).toBe(false);
      expect(isSameNodeId('invalid-a', SEQ_HEX)).toBe(false);
      // Direct case-insensitive string equality fast-path
      expect(isSameNodeId('  CustomPeer  ', 'custompeer')).toBe(true);
    });
  });
});
