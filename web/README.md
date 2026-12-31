# docs.jj-vcs.dev

This application powers <https://docs.jj-vcs.dev>, [built with
Starlight][starlight].

The content lives in `../docs/`. This directory contains the files necessary to
build the website.

## Commands

All commands are run from this directory:

| Command                   | Action                                           |
| :------------------------ | :----------------------------------------------- |
| `pnpm install`            | Installs dependencies                            |
| `pnpm run dev`            | Starts local dev server at `localhost:4321`      |
| `pnpm run build`          | Build your production site to `./dist/`          |
| `pnpm run preview`        | Preview your build locally, before deploying     |
| `pnpm run astro ...`      | Run CLI commands like `astro add`, `astro check` |
| `pnpm run astro --help`   | Get help using the Astro CLI                     |

## Why pnpm?

We use [pnpm](https://pnpm.io) rather than `npm` because it keeps one shared
copy of each package file. Installing the dependencies in another clone or
workspace is therefore fast and takes little extra disk space. The first install
and the build itself take about as long as with `npm`.

The pnpm version is set in the GitHub workflows and in `.config/mise.toml`. Don't
add a `packageManager` field to `package.json`: it makes other pnpm versions try
to switch to the pinned one, which failed when going from pnpm 10 (packaged by
Fedora) to pnpm 12.

## Further information

- [Starlight documentation][starlight]
- [Astro documentation](https://docs.astro.build)
- [Astro Discord server](https://astro.build/chat)

[starlight]: https://starlight.astro.build
