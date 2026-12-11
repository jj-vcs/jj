/**
 * Remark plugin that assigns more stable heading ids.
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
 * in a document (e.g. changelog and cli-reference), the heading ids are
 * disambiguated by appending a count:
 * - MkDocs:    ambiguous-heading_1
 * - Starlight: ambiguous-heading-1
 *
 * New releases or new CLI commands always break a lot of links using these
 * ids anyway, so preserving them doesn't matter. But since we are setting ids
 * ourselves, we also need to do the disambiguation ourselves anyway.
 */
import { visit } from 'unist-util-visit';

function toText(node) {
  if (node.type === 'html') return '';
  return node.value ?? (node.children ?? []).map(toText).join('');
}

export default function remarkStableHeadingId() {
  return (tree) => {
    const idToCount = new Map(); // track duplicate headings to disambiguate
    visit(tree, 'heading', (node) => {
      node.data ??= {};
      node.data.hProperties ??= {};
      if (node.data.hProperties.id) {
        return; // already has id set, e.g. via `{#custom-id}` syntax
      }
      const id = toText(node)
        .replace(/[^\w\s-]/g, '') // keep only word characters, spaces, dashes
        .trim()
        .toLowerCase()
        .replace(/[-\s]+/g, '-'); // consecutive spaces and dashes -> one dash
      const n = idToCount.get(id) ?? 0;
      idToCount.set(id, n + 1);
      node.data.hProperties.id = n ? `${id}_${n}` : id;
    });
  };
}
