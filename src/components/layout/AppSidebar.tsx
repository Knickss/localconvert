import {
  FileText,
  Image,
  Music,
  ShieldCheck,
  Video,
  type LucideIcon,
} from "lucide-react";

import { cn } from "@/lib/utils";

export type NavCategory = "documents" | "images" | "audio" | "video";

interface NavItem {
  id: NavCategory;
  label: string;
  icon: LucideIcon;
  available: boolean;
}

const NAV_ITEMS: NavItem[] = [
  { id: "documents", label: "Documents", icon: FileText, available: true },
  { id: "images", label: "Images", icon: Image, available: false },
  { id: "audio", label: "Audio", icon: Music, available: false },
  { id: "video", label: "Video", icon: Video, available: false },
];

export interface SidebarNavProps {
  activeCategory: NavCategory;
  onSelectCategory: (category: NavCategory) => void;
}

export function SidebarNav({
  activeCategory,
  onSelectCategory,
}: SidebarNavProps) {
  return (
    <div className="flex flex-1 flex-col justify-between p-3">
      <nav aria-label="Converter categories" className="space-y-1">
        <p className="px-3 pb-1.5 pt-2 text-[11px] font-semibold uppercase tracking-wider text-muted-foreground">
          Converters
        </p>
        {NAV_ITEMS.map((item) => {
          const Icon = item.icon;
          const isActive = item.id === activeCategory && item.available;

          return (
            <button
              key={item.id}
              type="button"
              disabled={!item.available}
              aria-current={isActive ? "page" : undefined}
              onClick={() => {
                if (item.available) {
                  onSelectCategory(item.id);
                }
              }}
              className={cn(
                "flex min-h-11 w-full items-center justify-between rounded-md px-3 text-sm font-medium transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background",
                isActive
                  ? "bg-accent text-accent-foreground"
                  : item.available
                    ? "text-foreground hover:bg-muted"
                    : "cursor-not-allowed text-muted-foreground/70",
              )}
            >
              <span className="flex items-center gap-2.5">
                <Icon
                  className={cn(
                    "h-4 w-4 shrink-0",
                    isActive ? "text-primary" : "text-muted-foreground",
                  )}
                  aria-hidden="true"
                />
                <span>{item.label}</span>
              </span>
              {!item.available && (
                <span className="text-[11px] font-normal text-muted-foreground/80">
                  Soon
                </span>
              )}
            </button>
          );
        })}
      </nav>

      <div className="mt-6 flex items-center gap-2 border-t px-3 pt-3 text-xs text-muted-foreground">
        <ShieldCheck
          className="h-3.5 w-3.5 shrink-0 text-primary"
          aria-hidden="true"
        />
        <span>100% offline · Local only</span>
      </div>
    </div>
  );
}

export interface AppSidebarProps {
  activeCategory: NavCategory;
  onSelectCategory: (category: NavCategory) => void;
}

export function AppSidebar({
  activeCategory,
  onSelectCategory,
}: AppSidebarProps) {
  return (
    <aside className="sticky top-14 hidden h-[calc(100dvh-3.5rem)] w-56 shrink-0 flex-col overflow-y-auto border-r bg-muted/20 md:flex">
      <SidebarNav
        activeCategory={activeCategory}
        onSelectCategory={onSelectCategory}
      />
    </aside>
  );
}
