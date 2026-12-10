/**
 * Remark plugin to strip .md extensions from relative links and resolve paths.
 *
 * This allows markdown files to use links like [text](other-file.md) which
 * work on GitHub, while producing clean URLs like /other-file/ in the built site.
 *
 * Links must be relative (not absolute) so they work with any base path
 * configuration. The key insight is that Starlight serves pages with trailing
 * slashes (e.g., /guides/divergence/), which browsers treat as directories.
 * For non-index files, we prepend ../ to counteract this behavior.
 *
 * Handles both inline links [text](url) and reference definitions [ref]: url
 */

import { visit } from 'unist-util-visit';
import path from 'node:path';

export default function remarkStripMdExtension() {
  return (tree, file) => {
    // Check if current file is an index file
    const isIndex = path.basename(file.history[0]) === 'index.md';

    visit(tree, ['link', 'definition'], (node) => {
      const url = node.url;
      if (!url || typeof url !== 'string') return;

      // Skip external links and anchors
      if (url.startsWith('http://') || url.startsWith('https://') || url.startsWith('#')) {
        return;
      }

      // Links must be relative
      if (url.startsWith('/')) {
        throw new Error(`Absolute link detected: ${url}`)
      }

      // Separate the path from hash/query
      const hashIndex = url.indexOf('#');
      const queryIndex = url.indexOf('?');
      let pathEnd = url.length;
      if (hashIndex !== -1) pathEnd = Math.min(pathEnd, hashIndex);
      if (queryIndex !== -1) pathEnd = Math.min(pathEnd, queryIndex);

      const linkPath = url.slice(0, pathEnd);
      const suffix = url.slice(pathEnd); // hash or query string

      // Strip .md or .mdx extension
      const pathWithoutMd = linkPath.replace(/\.(md|mdx)$/, '');

      if (pathWithoutMd === linkPath) {
        // No extension was stripped, preserve link unchanged
        return;
      }

      let resultPath;

      // Prepend ../ for non-index files to counteract trailing slash
      if (isIndex) {
        resultPath = pathWithoutMd;
      } else {
        resultPath = '../' + pathWithoutMd;
      }

      // Normalize the path to resolve ../ sequences
      // But keep it relative (don't let it become absolute)
      resultPath = path.posix.normalize(resultPath);

      // Handle index file targets: foo/index -> foo
      resultPath = resultPath.replace(/\/index$/, '');

      // Add trailing slash for Starlight's URL structure
      if (!resultPath.endsWith('/')) {
        resultPath += '/';
      }

      node.url = resultPath + suffix;
    });
  };
}
