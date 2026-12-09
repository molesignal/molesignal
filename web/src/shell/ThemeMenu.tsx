import { Moon, Sun, SunMoon } from 'lucide-react';
import * as React from 'react';
import { useTranslation } from 'react-i18next';

import type { PreferenceTheme } from '@/api/me';
import { chromeIconButtonSizeClass } from '@/shell/chrome';
import { cn } from '@/shell/lib/cn';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuTrigger,
} from '@/shell/ui/dropdown-menu';

const CHOICES: readonly PreferenceTheme[] = ['system', 'light', 'dark'];

/**
 * The theme, chosen from the top bar: the system's, or light or dark. Choosing one of the two
 * leaves the way back to the system's in the same menu, where a toggle between light and dark
 * left the system's behind for good.
 */
export function ThemeMenu({
  preference,
  onChoose,
}: {
  preference: PreferenceTheme;
  /** `origin` is the trigger, where the change grows from. */
  onChoose: (next: PreferenceTheme, origin: Element) => void;
}) {
  const { t } = useTranslation('shell');
  const label = t('chrome.theme', { current: t(`theme.${preference}`) });
  const Icon = preference === 'dark' ? Moon : preference === 'light' ? Sun : SunMoon;
  const triggerRef = React.useRef<HTMLButtonElement>(null);

  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <button
          ref={triggerRef}
          type="button"
          title={label}
          aria-label={label}
          data-testid="theme-toggle"
          className={cn(
            'ms-press relative hidden items-center justify-center rounded-md text-tx-2 md:flex',
            chromeIconButtonSizeClass,
            'hover:bg-bg-3 hover:text-tx-0 data-[state=open]:bg-bg-3 data-[state=open]:text-tx-0',
          )}
        >
          <Icon key={preference} className="h-4 w-4 animate-pop-in" />
        </button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="min-w-40">
        <DropdownMenuRadioGroup
          value={preference}
          onValueChange={(next) => {
            const choice = CHOICES.find((item) => item === next);
            if (choice && triggerRef.current) onChoose(choice, triggerRef.current);
          }}
        >
          {CHOICES.map((choice) => (
            <DropdownMenuRadioItem key={choice} value={choice} data-theme-choice={choice}>
              {t(`theme.${choice}`)}
            </DropdownMenuRadioItem>
          ))}
        </DropdownMenuRadioGroup>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}
