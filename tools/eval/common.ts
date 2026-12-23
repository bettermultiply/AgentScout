import { readFileSync } from 'node:fs';
import { parseArgs } from 'node:util';
import { isObject } from '../replay/types.ts';

export type Row = Record<string, unknown>;
export const obj = (value: unknown): Row => isObject(value) ? value : {};
export const rows = (value: unknown): Row[] => Array.isArray(value) ? value.map(obj) : [];
export const str = (value: unknown) => typeof value === 'string' && value.length ? value : undefined;
export const num = (value: unknown) => typeof value === 'number' && Number.isFinite(value) ? value : undefined;
export const key = (...values: unknown[]) => JSON.stringify(values);
export const jsonFile = (file: string): unknown => JSON.parse(readFileSync(file, 'utf8'));
export const output = (value: unknown, json = false) => console.log(JSON.stringify(value, null, json ? undefined : 2));
export function required(value: unknown, field: string): string {
  const result = str(value);
  if (!result) throw Error(`Missing ${field}`);
  return result;
}
export function nonnegative(value: unknown, field: string, integer = false): number {
  const result = typeof value === 'string' && value.trim() ? Number(value) : num(value);
  if (result === undefined || !Number.isFinite(result) || result < 0 || (integer && !Number.isSafeInteger(result))) throw Error(`Invalid ${field}`);
  return result;
}
export function random(seed: number) {
  let state = seed >>> 0;
  return () => {
    state = (state + 0x6D2B79F5) >>> 0;
    let t = Math.imul(state ^ (state >>> 15), state | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}
export const budgetOptions = {
  'allow-live-model': { type: 'boolean' }, 'max-calls': { type: 'string' },
  'max-cost-usd': { type: 'string' }, 'approval-note': { type: 'string' },
} as const;
export const options = {
  json: { type: 'boolean' }, seed: { type: 'string', default: '1' }, ...budgetOptions,
} as const;
export { parseArgs };
