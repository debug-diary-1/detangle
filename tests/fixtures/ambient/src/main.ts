import api from "host-api";
import home from "~icons/mdi/home";
import page from "virtual:pages/a";
import other from "virtual:other";
import { registerSW } from "virtual:pwa-register";
import { info } from "virtual:pwa-info";
// None of these is declared anywhere: each must still be reported.
import typo from "host-apy";
import augmented from "augmented";
import hidden from "virtual-hidden:x";
import logo from "assets/missing.svg";
import "./missing.svg";
// A declared scheme in front of a relative path names a file: the one that
// is there resolves through the declaration, the one that isn't is reported.
import css from "virtual:./plain.js";
import noExt from "virtual:./plain";
import gone from "virtual:./gone.css";

export type Main = { api: typeof api };
export const all = [home, page, other, registerSW, info, typo, augmented, hidden, logo, css, noExt, gone];
