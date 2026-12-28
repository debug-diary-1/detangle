// No tsconfig with the alias names this file.
import { util } from "~/util";
import { ui } from "@root/ui/src/index";
// tsconfig.aliases.json has this alias, and names no files.
import { ui as viaBase } from "@base/ui/src/index";

export const all = [util, ui, viaBase];
