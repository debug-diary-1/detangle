// Through tsconfig.web.json, next to the nearest tsconfig.json.
import { Button } from "./Button";
import { Icon } from "./Icon.js";
import { menu } from "./menu";
import { util } from "~/util";
import { Label } from "~/Label";
// Through the root tsconfig.json, above the nearest one.
import { ui } from "@root/ui/src/index";
// tsconfig.spec.json doesn't name this file.
import { ui as viaSpec } from "@acme/ui";
// Not there with any suffix.
import { Gone } from "./Gone";

export const all = [Button, Icon, menu, util, Label, ui, viaSpec, Gone];
