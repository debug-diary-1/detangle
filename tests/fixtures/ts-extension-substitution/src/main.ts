// Each written extension names a file that isn't there; TypeScript takes
// another file of the same name (see the test for which).
import { schema } from "./schema.ts";
import type { Options } from "./types.ts";
import { dom } from "./dom.d.ts";
import { view } from "./view.tsx";
import { panel } from "./panel.ts";
import { mod } from "./mod.mts";
import { legacy } from "./legacy.d.cts";
import { widget } from "./widget.jsx";
// Not there under any extension TypeScript tries.
import { gone } from "./gone.ts";
import { cross } from "./cross.mts";

export const all: Options = [schema, dom, view, panel, mod, legacy, widget, gone, cross];
