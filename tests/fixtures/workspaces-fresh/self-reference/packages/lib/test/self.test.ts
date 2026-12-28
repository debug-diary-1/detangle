import { lib } from "@w/lib";
import { sub } from "@w/lib/sub";
// Not in `exports`: a package reaches itself by name only through them.
import { internal } from "@w/lib/src/internal";
export const t = [lib, sub, internal];
