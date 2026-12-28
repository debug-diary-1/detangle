// Fails with packages/kit/tsconfig.json; the test project, which holds this
// file because kit.test.ts imports the package, has the alias.
import { core } from "@acme/core";
import { gone } from "@acme/gone";
import { leaf } from "@acme/more/index";
import { leaf as none } from "@acme/more";
export const a = [core, gone, leaf, none];
