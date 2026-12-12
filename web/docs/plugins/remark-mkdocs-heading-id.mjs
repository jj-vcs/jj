/**
 * Remark plugin that assigns heading ids like MkDocs.
 *
 * This preserves old links containing anchors. It's not completely identical
 * with MkDocs, but close enough for our purpose.
 *
 * In the changelog, a section for a release (e.g. v0.48.0) gets these ids:
 * - MkDocs:    0480-2026-12-03
 * - Starlight: 0480---2026-12-03
 *
 * This is bad, we want to preserve existing links to specific release sections
 * of the changelog. Therefore, replace chains of dashes with just one.
 *
 * Another thing we have to handle: If the same heading exists multiple times
 * in a document (e.g. changelog and cli-reference), the heading ids need to be
 * disambiguated. MkDocs appends a count (#new-features_3), which breaks
 * whenever a new release or CLI command is added. Instead, we prefix
 * duplicate ids with the id of their parent heading:
 * - changelog:     new-features_123 => 0480-2026-12-03-new-features
 * - cli-reference: options_123      => jj-commit-options
 * If that doesn't make an id unique (or there is no parent heading), we fall
 * back to appending a count like MkDocs does.
 */
import { visit } from 'unist-util-visit';

function toText(node) {
  if (node.type === 'html') return '';
  return node.value ?? (node.children ?? []).map(toText).join('');
}

function slugify(text) {
  return text
    .replace(/[^\w\s-]/g, '') // keep only word characters, spaces, dashes
    .trim()
    .toLowerCase()
    .replace(/[-\s]+/g, '-'); // consecutive spaces and dashes -> one dash
}

export default function remarkMkdocsHeadingId() {
  return (tree) => {
    // first pass: generate ids and count them
    const headings = [];
    const counts = new Map(); // TODO: rename to id_counts in both commits
    visit(tree, 'heading', (node) => {
      node.data ??= {};
      node.data.hProperties ??= {};
      // keep ids that are already set, e.g. via `{#custom-id}` syntax
      const custom = node.data.hProperties.id;
      const id = custom ?? slugify(toText(node));
      headings.push({ node, id, custom });
      counts.set(id, (counts.get(id) ?? 0) + 1);
    });

    // second pass: disambiguate duplicates
    const ancestors = []; // TODO: track ancestor stack in first pass, store parent in `headings` directly ?
    const seen = new Map(); // TODO: remove this, use counts instead
    for (const heading of headings) {
      while (ancestors.at(-1)?.node.depth >= heading.node.depth) {
        ancestors.pop();
      }
      const parent = ancestors.at(-1);
      if (!heading.custom) {
        let id = heading.id;
        if (parent && counts.get(id) > 1) {
          id = `${parent.id}-${id}`;
        }
        const n = seen.get(id) ?? 0;
        heading.id = n ? `${id}_${n}` : id;
        heading.node.data.hProperties.id = heading.id;
      }
      seen.set(heading.id, (seen.get(heading.id) ?? 0) + 1);
      ancestors.push(heading);
    }
  };
}
