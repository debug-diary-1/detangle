import { element } from 'elements';
import { decorator } from 'elements/decorators.js';
import { internal } from '#internal';
// No source for these: still build output that isn't there.
import { gone } from 'elements/gone.js';
import { gone2 } from '#gone';
// Not in outDir, so not mapped to src/plain.ts.
import { plain } from 'elements/plain.js';
export const all = [element, decorator, internal, gone, gone2, plain];
