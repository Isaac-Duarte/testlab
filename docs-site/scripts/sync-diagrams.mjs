// Copies single-source SVG diagrams from ../docs/diagrams/ into public/images/ before Astro builds.
import { copyFileSync, mkdirSync, readdirSync, rmSync } from 'node:fs';
import { join } from 'node:path';

const srcDir = new URL('../../docs/diagrams/', import.meta.url).pathname;
const dstDir = new URL('../public/images/', import.meta.url).pathname;
const svgs = readdirSync(srcDir).filter((f) => f.endsWith('.svg'));

if (!svgs.length) throw new Error(`No SVG diagrams found in ${srcDir}`);

rmSync(dstDir, { recursive: true, force: true });
mkdirSync(dstDir, { recursive: true });
for (const file of svgs) copyFileSync(join(srcDir, file), join(dstDir, file));
