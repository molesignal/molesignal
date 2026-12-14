import { ChevronDown, CircleAlert, Wand2 } from 'lucide-react';
import * as React from 'react';
import { useTranslation } from 'react-i18next';

import type { KnowledgeFinding } from '@/api/agent/knowledge';
import { formatMicrosActive } from '@/lib/time';
import { ChromeButton } from '@/shell/chrome';
import { cn } from '@/shell/lib/cn';

/**
 * What the base's check found worth a look, on one line that opens into the
 * list: a reference to a missing file, a file MOLE.md does not lead to, lines
 * marked as conflicts, a fact not verified for long, a file too long to read
 * at once. A finding with a file opens it; /tidy-knowledge works through them
 * with Mole Agent.
 */
export function KnowledgeFindings({
  findings,
  canEdit,
  onOpenFile,
  onTidy,
}: {
  findings: readonly KnowledgeFinding[];
  canEdit: boolean;
  onOpenFile: (path: string) => void;
  onTidy: () => void;
}) {
  const { t } = useTranslation('agent');
  const [open, setOpen] = React.useState(false);
  if (findings.length === 0) return null;

  return (
    <div data-agent-knowledge-findings={findings.length} className="border-b border-bd-0 bg-[var(--yellow-tint)]">
      <div className="flex flex-wrap items-center gap-2 px-4 py-1.5 text-xs text-[var(--yellow-ink)]">
        <CircleAlert aria-hidden="true" className="h-3.5 w-3.5 shrink-0" />
        <button
          type="button"
          aria-expanded={open}
          onClick={() => setOpen((current) => !current)}
          className="flex min-w-0 flex-1 items-center gap-1 text-left"
        >
          <span className="min-w-0 truncate">{t('knowledge.findings.summary', { count: findings.length })}</span>
          <ChevronDown
            aria-hidden="true"
            className={cn('h-3.5 w-3.5 shrink-0 transition-transform', open && 'rotate-180')}
          />
        </button>
        {canEdit && (
          <ChromeButton size="sm" onClick={onTidy}>
            <Wand2 className="h-3.5 w-3.5" />
            {t('knowledge.findings.tidy')}
          </ChromeButton>
        )}
      </div>
      {open && (
        <ul className="flex max-h-[220px] flex-col gap-px overflow-auto px-2 pb-2">
          {findings.map((finding, index) => (
            <li key={`${finding.kind}:${finding.path ?? ''}:${finding.target ?? ''}:${index}`}>
              <FindingRow finding={finding} onOpenFile={onOpenFile} />
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function FindingRow({
  finding,
  onOpenFile,
}: {
  finding: KnowledgeFinding;
  onOpenFile: (path: string) => void;
}) {
  const { t } = useTranslation('agent');
  const text = t(`knowledge.findings.kinds.${finding.kind}`, {
    path: finding.path ?? '',
    target: finding.target ?? '',
    count: finding.count ?? 0,
    time: finding.at ? formatMicrosActive(finding.at) : '',
  });
  const path = finding.path;
  const className = 'flex w-full items-center rounded-md px-2 py-1 text-left text-xs text-tx-1';

  if (!path) return <p className={className}>{text}</p>;
  return (
    <button
      type="button"
      data-agent-knowledge-finding={finding.kind}
      onClick={() => onOpenFile(path)}
      className={cn(className, 'hover:bg-bg-1')}
    >
      <span className="min-w-0 truncate">{text}</span>
    </button>
  );
}
