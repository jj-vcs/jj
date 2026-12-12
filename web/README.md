# docs.jj-vcs.dev

This application powers <https://docs.jj-vcs.dev>, [built with
Starlight][starlight].

The content lives in `../docs/`. This directory contains the files necessary to
build the website.

## Commands

All commands are run from this directory:

| Command                   | Action                                           |
| :------------------------ | :----------------------------------------------- |
| `npm install`             | Installs dependencies                            |
| `npm run dev`             | Starts local dev server at `localhost:4321`      |
| `npm run build`           | Build your production site to `./dist/`          |
| `npm run preview`         | Preview your build locally, before deploying     |
| `npm run astro ...`       | Run CLI commands like `astro add`, `astro check` |
| `npm run astro -- --help` | Get help using the Astro CLI                     |

## Further information

- [Starlight documentation][starlight]
- [Astro documentation](https://docs.astro.build)
- [Astro Discord server](https://astro.build/chat)

[starlight]: https://starlight.astro.build
