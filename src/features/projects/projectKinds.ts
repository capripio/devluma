import type { ProjectKind, WebApp } from "../../types/dto";

interface KindInfo {
  kind: ProjectKind;
  label: string;
  /** "New WordPress site", "Name of the PHP project". */
  noun: string;
  description: string;
  /** What the project gets, in plain words. */
  gets: string;
  /** Created by the app installer. */
  app?: WebApp;
  /** What to do first once it's ready. */
  next: string;
}

export const KINDS: KindInfo[] = [
  {
    kind: "wordpress",
    label: "WordPress",
    noun: "WordPress site",
    description: "A blog, shop or website you manage in the browser.",
    gets: "PHP, a MariaDB database and a local address",
    app: "wordpress",
    next: "Open the website to choose its title and your admin account.",
  },
  {
    kind: "laravel",
    label: "Laravel",
    noun: "Laravel project",
    description: "A PHP framework for full web applications.",
    gets: "PHP, Composer, Node.js, SQLite and a local address",
    app: "laravel",
    next: "Open the website, then edit routes/web.php. Artisan commands work in the project's terminal.",
  },
  {
    kind: "symfony",
    label: "Symfony",
    noun: "Symfony project",
    description: "A PHP framework built from reusable components.",
    gets: "PHP, Composer and a local address",
    app: "symfony",
    next: "Open the website, then add your first controller in src/Controller.",
  },
  {
    kind: "php",
    label: "PHP",
    noun: "PHP project",
    description: "Plain PHP, or any PHP code of your own.",
    gets: "PHP, Composer, a database and a local address",
    next: "Open the website, then edit the files in the project folder and reload.",
  },
  {
    kind: "node",
    label: "Node.js",
    noun: "Node.js project",
    description: "JavaScript or TypeScript: React, Vue, Next.js, Express and others.",
    gets: "Node.js with npm, ready in a terminal",
    next: "Open a terminal and run npm install, or npm create vite@latest . in an empty folder. Your app's own dev server prints its address.",
  },
  {
    kind: "python",
    label: "Python",
    noun: "Python project",
    description: "Scripts, or web apps with Django, Flask or FastAPI.",
    gets: "Python with pip, ready in a terminal",
    next: "Open a terminal and run python -m venv .venv. Terminals opened after that use it.",
  },
  {
    kind: "static",
    label: "HTML site",
    noun: "HTML site",
    description: "HTML, CSS and JavaScript files without a server language.",
    gets: "A local address",
    next: "Open the website, then edit the files in the project folder and reload.",
  },
];

export function kindInfo(kind: ProjectKind): KindInfo {
  return KINDS.find((k) => k.kind === kind)!;
}
