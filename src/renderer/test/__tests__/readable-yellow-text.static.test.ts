import { readdirSync, readFileSync } from 'node:fs';
import { join, relative, sep } from 'node:path';
import ts from 'typescript';
import { expect, it } from 'vitest';

const renderer = join(process.cwd(), 'src/renderer');
const brightClass = /(?:^|:)text-(?:yellow-[345]00|amber-[34]00|\(--pos-s-yellow\)|\[(?:color:)?#(?:facc15|fde047|fbbf24)\])(?:!|\/[\w[\].]+)?$/i;
const brightHex = /^#(?:facc15|fde047|fbbf24)$/i;

// These values reach icons through props or inherited currentColor.
const indirectIconColors: Record<string, readonly string[]> = {
  'components/NavigationSidebar.tsx': ["return 'text-yellow-400';", "return 'text-yellow-500';"],
  'components/order/OrderCard.tsx': ['className="h-7 w-7 text-[#facc15]"'],
  'components/updates/UpdateNotification.tsx': ['className="flex items-center space-x-3 text-amber-300"'],
  'pages/CustomerDisplayPage.tsx': ["color: 'text-amber-400'", "color: 'text-yellow-400'"],
  'pages/IntegrationsPage.tsx': ['color="#facc15"'],
  'pages/PaymentTerminalsPage.tsx': ['color="#facc15"'],
};

function inDarkColorBranch(node: ts.Node, file: ts.SourceFile): boolean {
  let child = node;
  for (let parent = node.parent; parent; child = parent, parent = parent.parent) {
    if (!ts.isConditionalExpression(parent)) continue;
    const condition = parent.condition.getText(file);
    if (child === parent.whenTrue && /^(?:isDark|(?:resolvedTheme|theme) === ['"]dark['"])$/.test(condition)) return true;
    if (child === parent.whenFalse && /^(?:resolvedTheme|theme) === ['"]light['"]$/.test(condition)) return true;
  }
  return false;
}

function importedIcons(file: ts.SourceFile): Set<string> {
  const icons = new Set<string>();
  for (const statement of file.statements) {
    if (!ts.isImportDeclaration(statement) || !ts.isStringLiteral(statement.moduleSpecifier)) continue;
    if (!/^(?:lucide-react|react-icons\/)/.test(statement.moduleSpecifier.text)) continue;
    const bindings = statement.importClause?.namedBindings;
    if (bindings && ts.isNamedImports(bindings)) {
      for (const element of bindings.elements) icons.add(element.name.text);
    }
  }
  return icons;
}

function hasIconForeground(node: ts.Node, file: ts.SourceFile, pathname: string, icons: Set<string>): boolean {
  for (let owner = node.parent; owner && !ts.isSourceFile(owner); owner = owner.parent) {
    if (indirectIconColors[pathname]?.includes(owner.getText(file))) return true;
    if (ts.isPropertyAssignment(owner)) {
      return /^(?:iconClass|iconClassName|iconColor)$/.test(owner.name.getText(file));
    }
    if (ts.isJsxAttribute(owner)) {
      const tag = owner.parent.parent.tagName.getText(file);
      return icons.has(tag) || /^(?:svg|path|circle|ellipse|line|polygon|polyline|rect|g|use)$/.test(tag);
    }
  }
  return false;
}

it('keeps bright yellow text foregrounds off light-theme surfaces', () => {
  const hits: string[] = [];
  const scan = (directory: string) => {
    for (const entry of readdirSync(directory, { withFileTypes: true })) {
      const filename = join(directory, entry.name);
      if (entry.isDirectory()) {
        if (entry.name !== '__tests__') scan(filename);
        continue;
      }
      if (!entry.name.endsWith('.tsx')) continue;
      const pathname = relative(renderer, filename).split(sep).join('/');
      const file = ts.createSourceFile(filename, readFileSync(filename, 'utf8'), ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
      const icons = importedIcons(file);
      const check = (node: ts.Node, token: string) => {
        if (inDarkColorBranch(node, file) || hasIconForeground(node, file, pathname, icons)) return;
        const line = file.getLineAndCharacterOfPosition(node.getStart(file)).line + 1;
        hits.push(`${pathname}:${line} ${token}`);
      };
      const visit = (node: ts.Node) => {
        if (ts.isStringLiteralLike(node) || ts.isTemplateLiteralToken(node)) {
          for (const token of node.text.split(/\s+/)) {
            if (brightClass.test(token) && !token.split(':').includes('dark')) check(node, token);
          }
          if (brightHex.test(node.text)) {
            let owner = node.parent;
            while (ts.isConditionalExpression(owner) || ts.isJsxExpression(owner) || ts.isParenthesizedExpression(owner)) {
              owner = owner.parent;
            }
            if ((ts.isPropertyAssignment(owner) || ts.isJsxAttribute(owner)) &&
              /^(?:color|textColor|foreground|['"]color['"])$/.test(owner.name.getText(file))) {
              check(node, `${owner.name.getText(file)}=${node.text}`);
            }
          }
        }
        ts.forEachChild(node, visit);
      };
      visit(file);
    }
  };
  scan(renderer);
  expect(hits).toEqual([]);
});
