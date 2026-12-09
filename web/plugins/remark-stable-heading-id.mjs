/**
 * Remark plugin that assigns more stable heading ids.
 *
 * This preserves old links containing anchors. It's not completely identical
 * with MkDocs, but close enough for our purpose. It also handles duplicate
 * heading ids better than stock Starlight for our use case.
 *
 * In the changelog, a section for a release (e.g. v0.48.0) gets these ids:
 * - MkDocs:    0480-2026-12-03
 * - Starlight: 0480---2026-12-03
 *
 * This is bad, we want to preserve existing links to specific release sections
 * of the changelog. Therefore, replace chains of dashes with just one.
 *
 * Another thing we have to handle: If the same heading exists multiple times
 * in a document (often the case in changelog and cli-reference), the heading
 * ids need to be disambiguated. MkDocs appends a count (ambiguous-id_3), which
 * breaks whenever a new release or CLI command is added. Instead, we try to
 * prefix duplicate ids with the id of their parent heading:
 * - changelog:     new-features_123 => 0480-2026-12-03-new-features
 * - cli-reference: options_123      => jj-commit-options
 *
 * If that doesn't make an id unique (or there is no parent heading), we fall
 * back to appending a count.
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

export default function remarkStableHeadingId() {
  return (tree) => {
    // first pass: generate ids and count them
    const headings = [];
    const ancestors = [];
    const idToCount = new Map();
    visit(tree, 'heading', (node) => {
      node.data ??= {};
      node.data.hProperties ??= {};
      // keep ids that are already set, e.g. via `{#custom-id}` syntax
      const custom = node.data.hProperties.id;
      const id = custom ?? slugify(toText(node));
      const depth = node.depth;

      // update ancestor stack to determine parent
      while (ancestors.at(-1)?.depth >= depth) {
        ancestors.pop();
      }
      const parent = ancestors.at(-1);
      ancestors.push({ depth, id });

      headings.push({ node, id, custom, parent });
      idToCount.set(id, (idToCount.get(id) ?? 0) + 1);
    });

    // second pass: disambiguate duplicates
    const idToSeen = new Map();
    for (let { node, id, custom, parent } of headings) {
      if (custom) {
        if (idToCount.get(custom) > 1) {
          throw new Error(`conflicted custom heading detected: ${id}`);
        }
        idToSeen.set(id, (idToSeen.get(id) ?? 0) + 1);
        continue;
      }

      // if heading is ambiguous, try to disambiguate via parent
      if (parent && idToCount.get(id) > 1) {
        id = `${parent.id}-${id}`;
      }

      const seen = idToSeen.get(id) ?? 0;
      idToSeen.set(id, seen + 1);

      // If id was seen previously, parent disambiguation didn't work.
      // Fall back to numbered disambiguation.
      id = seen ? `${id}-${seen}` : id;

      node.data.hProperties.id = id;
    }
  };
}
