/**
 * Remark plugin to include markdown from external files.
 *
 * Usage in markdown:
 *   ::include{file="../path/to/file.md" start="<!-- BEGIN MARKDOWN-->" headingOffset=2}
 *
 * Options:
 *   - file: Path to the file to include (relative to the markdown file)
 *   - start: Optional marker to start including from (content after this marker)
 *   - end: Optional marker to stop including at (content before this marker)
 *   - headingOffset: Optional depth to add to headings of included file
 *   - stripLinkPrefix: Optional string prefix to strip from links
 */

import fs from 'node:fs';
import path from 'node:path';
import { visit } from 'unist-util-visit';
import { fromMarkdown } from 'mdast-util-from-markdown';
import { gfm } from 'micromark-extension-gfm';
import { gfmFromMarkdown } from 'mdast-util-gfm';

export default function remarkIncludeMarkdown(options = {}) {
  const { basePath = process.cwd() } = options;

  return (tree, file) => {
    const includes = [];

    // Find all ::include directives
    visit(tree, 'leafDirective', (node, index, parent) => {
      if (node.name !== 'include') return;

      const filePath = node.attributes?.file;
      if (!filePath) {
        console.warn('::include directive missing "file" attribute');
        return;
      }

      // Resolve the file path relative to the docs directory
      const resolvedPath = path.resolve(file.history[0], filePath);
      console.log(
        file.history[0],
        filePath,
        resolvedPath,
      );

      if (!fs.existsSync(resolvedPath)) {
        console.warn(`Include file not found: ${resolvedPath}`);
        return;
      }

      let content = fs.readFileSync(resolvedPath, 'utf-8');

      // Handle start marker
      const startMarker = node.attributes?.start;
      if (startMarker) {
        const startIndex = content.indexOf(startMarker);
        if (startIndex !== -1) {
          content = content.slice(startIndex + startMarker.length);
        }
      }

      // Handle end marker
      const endMarker = node.attributes?.end;
      if (endMarker) {
        const endIndex = content.indexOf(endMarker);
        if (endIndex !== -1) {
          content = content.slice(0, endIndex);
        }
      }

      content = content.trim();

      // Parse the included markdown into AST nodes with GFM support
      const includedTree = fromMarkdown(content, {
        extensions: [gfm()],
        mdastExtensions: [gfmFromMarkdown()],
      });

      // Strip prefix from links
      const stripLinkPrefix = node.attributes?.stripLinkPrefix;
      if (stripLinkPrefix) {
        visit(includedTree, ['link', 'definition'], (n) => {
          if (n.url.startsWith(stripLinkPrefix)) {
            n.url = n.url.slice(stripLinkPrefix.length);
          }
        });
      }

      let nodes = includedTree.children;

      // Handle heading offset
      const headingOffset = parseInt(node.attributes?.headingOffset);
      if (headingOffset) {
        nodes = nodes.map((n) =>
          n.type === "heading"
            ? { ...n, depth: n.depth + headingOffset }
            : n
        );
      }

      // Store for later replacement (can't modify during visit)
      includes.push({ index, parent, nodes });
    });

    // Replace directives with included content (in reverse to maintain indices)
    for (const { index, parent, nodes } of includes.reverse()) {
      parent.children.splice(index, 1, ...nodes);
    }
  };
}
