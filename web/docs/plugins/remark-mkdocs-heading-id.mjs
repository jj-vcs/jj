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
 * in a document (e.g. changelog and cli-reference), the heading ids are
 * disambiguated by appending a count:
 * - MkDocs:    ambiguous-heading_1
 * - Starlight: ambiguous-heading-1
 *
 * New releases or new CLI commands pretty much break all links using these ids
 * anyway, so it doesn't really matter. But since we are setting ids ourselves,
 * we also need to do that disambiguation ourselves.
 */
import { visit } from 'unist-util-visit';

function toText(node) {
  if (node.type === 'html') return '';
  return node.value ?? (node.children ?? []).map(toText).join('');
}

export default function remarkMkdocsHeadingId() {
  return (tree) => {
    const counts = new Map(); // track duplicate headings for disambiguation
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
      const n = counts.get(id) ?? 0;
      counts.set(id, n + 1);
      node.data.hProperties.id = n ? `${id}_${n}` : id;
    });
  };
}
