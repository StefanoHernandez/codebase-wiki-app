import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { makeTempRepo, runValidator } from './helpers/fixture.ts';
import { parseSchemaMarkdown } from '../src/lib/schema-parser.ts';
import { parseFrontmatter } from '../src/lib/frontmatter.ts';
import { parseTrackerMarkdown, parseHandoffMarkdown } from '../src/lib/markdown-tables.ts';
import { parseRiskRegister } from '../src/lib/wiki-extras.ts';
import { listDecisions } from '../src/lib/decisions.ts';
import { coreRead } from '../src/lib/budgets.ts';

function runParserValidatorParityOn(wikiPath: string, isFixture: boolean) {
  const report = runValidator(wikiPath);
  assert.equal(report.status, 0, `Validator failed on ${wikiPath}:\n${report.output}`);

  // Read all markdown files in wikiPath recursively
  const pages: Array<{ relPath: string; markdown: string; sizeBytes: number }> = [];
  function walk(dir: string) {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) {
        walk(full);
      } else if (entry.isFile() && entry.name.endsWith('.md')) {
        const relPath = path.relative(wikiPath, full).replaceAll('\\', '/');
        const markdown = fs.readFileSync(full, 'utf8');
        const sizeBytes = fs.statSync(full).size;
        pages.push({ relPath, markdown, sizeBytes });
      }
    }
  }
  walk(wikiPath);

  const schemaPage = pages.find((p) => p.relPath === 'SCHEMA.md');
  assert.ok(schemaPage, 'SCHEMA.md must exist');
  const schema = parseSchemaMarkdown(schemaPage.markdown);
  assert.equal(schema.hasCoreMap, true);

  for (const [role, rel] of Object.entries(schema.coreMap)) {
    if (!rel || rel.endsWith('/')) continue;
    const exists = pages.some((p) => p.relPath === rel);
    assert.ok(exists, `CoreMap file for role '${role}' (${rel}) must exist`);
  }

  const excluded = schema.excludedGlobs;
  for (const page of pages) {
    const isExcluded = excluded.some((g) => page.relPath.includes(g));
    if (isExcluded) continue;

    const fm = parseFrontmatter(page.markdown);
    const isSpecial = ['index.md', 'log.md', 'SCHEMA.md'].includes(page.relPath);
    if (!isSpecial) {
      assert.ok(fm.fields.title, `Page ${page.relPath} must have title in frontmatter`);
      assert.ok(Array.isArray(fm.sources), `Page ${page.relPath} must have sources in frontmatter`);
    }
  }

  // Parse tracker, handoff, risks, decisions, coreRead
  const trackerPage = pages.find((p) => p.relPath === schema.coreMap.tracker);
  if (trackerPage) {
    const tracker = parseTrackerMarkdown(trackerPage.markdown);
    if (!isFixture) {
      assert.ok(tracker.open.length > 0, 'Tracker open count > 0 on repo wiki');
      assert.ok(tracker.done.length > 0, 'Tracker done count > 0 on repo wiki');
    }
  }

  const handoffPage = pages.find((p) => p.relPath === schema.coreMap.handoff);
  if (handoffPage) {
    parseHandoffMarkdown(handoffPage.markdown);
  }

  const risksPage = pages.find((p) => p.relPath === schema.coreMap.risks);
  if (risksPage) {
    parseRiskRegister(risksPage.markdown);
  }

  const decisionsDir = schema.coreMap.decisions || 'project/decisions/';
  const decisions = listDecisions(pages, decisionsDir);
  assert.ok(Array.isArray(decisions));

  const core = coreRead(pages, schema.coreMap);
  assert.ok(core.total > 0);
}

test('parser-validator parity on fixture wiki', () => {
  const temp = makeTempRepo();
  try {
    runParserValidatorParityOn(temp.wiki, true);
  } finally {
    temp.cleanup();
  }
});

test('parser-validator parity on repo wiki', () => {
  const repoWiki = path.resolve('wiki');
  if (fs.existsSync(repoWiki)) {
    runParserValidatorParityOn(repoWiki, false);
  }
});
