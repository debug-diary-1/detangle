// Through the root tsconfig.spec.json, which names the tests.
import { ui } from "@acme/ui";
// Its alias points at a file that isn't there, and at one only `.json` finds.
import { gone } from "@acme/gone";
import settings from "@acme/settings";
// tsconfig.web.json excludes the tests, so no suffix and no `~`.
import { Button } from "./Button";
import { util } from "~/util";

export const all = [ui, gone, settings, Button, util];
