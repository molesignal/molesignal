import { Toaster as Sonner, toast as sonnerToast } from 'sonner';

import { useTheme } from '@/shell/ThemeBootstrap';

type ToasterProps = React.ComponentProps<typeof Sonner>;

export function Toaster(props: ToasterProps) {
  // The toasts take the theme the app shows, not the system's: the two differ when someone
  // chose a theme of their own.
  const { theme } = useTheme();

  return (
    <Sonner
      theme={theme}
      position="top-right"
      className="toaster group"
      closeButton
      toastOptions={{
        classNames: {
          toast:
            'group toast group-[.toaster]:bg-surface group-[.toaster]:text-foreground group-[.toaster]:border-border group-[.toaster]:shadow-lg',
          description: 'group-[.toast]:text-muted-foreground',
          actionButton: 'group-[.toast]:bg-primary group-[.toast]:text-primary-foreground',
          cancelButton: 'group-[.toast]:bg-muted group-[.toast]:text-muted-foreground',
        },
      }}
      {...props}
    />
  );
}

type Toast = typeof sonnerToast;

/**
 * How long a failure stays: long enough to read what went wrong and what to do, where the
 * four seconds of a confirmation would take it away first. It has a close button like the rest.
 */
export const ERROR_TOAST_DURATION_MS = 12_000;

const error: Toast['error'] = (message, data) =>
  sonnerToast.error(message, { duration: ERROR_TOAST_DURATION_MS, ...data });

/** Sonner's `toast`, with failures held longer. */
export const toast: Toast = Object.assign((...args: Parameters<Toast>) => sonnerToast(...args), {
  ...sonnerToast,
  error,
});
