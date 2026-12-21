import { Menu, Moon, Sun } from "lucide-react";

import { Button } from "@/components/ui/button";
import { useTheme } from "@/lib/theme/theme-provider";

export interface AppHeaderProps {
  onOpenMobileNav: () => void;
}

export function AppHeader({ onOpenMobileNav }: AppHeaderProps) {
  const { theme, toggleTheme } = useTheme();
  const isDark = theme === "dark";

  return (
    <header className="sticky top-0 z-30 flex h-14 shrink-0 items-center justify-between border-b bg-background px-4 sm:px-6">
      <div className="flex items-center gap-2">
        <Button
          type="button"
          variant="ghost"
          size="icon"
          onClick={onOpenMobileNav}
          aria-label="Open navigation"
          className="min-h-11 min-w-11 md:hidden"
        >
          <Menu className="h-5 w-5" aria-hidden="true" />
        </Button>
        <span className="text-lg font-semibold tracking-tight text-foreground">
          localconvert
        </span>
      </div>

      <Button
        type="button"
        variant="outline"
        size="sm"
        onClick={toggleTheme}
        aria-label={
          isDark ? "Switch to light mode" : "Switch to dark mode"
        }
        className="min-h-11 gap-2 px-3 sm:min-h-9"
      >
        {isDark ? (
          <Sun className="h-4 w-4" aria-hidden="true" />
        ) : (
          <Moon className="h-4 w-4" aria-hidden="true" />
        )}
        <span className="hidden sm:inline">{isDark ? "Light" : "Dark"}</span>
      </Button>
    </header>
  );
}
