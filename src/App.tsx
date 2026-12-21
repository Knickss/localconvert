import { useState } from "react";

import { AppHeader } from "@/components/layout/AppHeader";
import {
  AppSidebar,
  SidebarNav,
  type NavCategory,
} from "@/components/layout/AppSidebar";
import { Sheet } from "@/components/ui/sheet";
import { DocumentsPage } from "@/features/documents/DocumentsPage";

export function App() {
  const [activeCategory, setActiveCategory] =
    useState<NavCategory>("documents");
  const [mobileNavOpen, setMobileNavOpen] = useState(false);

  const handleSelectCategory = (category: NavCategory) => {
    setActiveCategory(category);
    setMobileNavOpen(false);
  };

  return (
    <div className="flex min-h-[100dvh] flex-col bg-background text-foreground">
      <AppHeader onOpenMobileNav={() => setMobileNavOpen(true)} />

      <div className="flex flex-1 min-h-0">
        <AppSidebar
          activeCategory={activeCategory}
          onSelectCategory={handleSelectCategory}
        />

        <main className="min-w-0 flex-1">
          <DocumentsPage />
        </main>
      </div>

      <Sheet
        open={mobileNavOpen}
        onOpenChange={setMobileNavOpen}
        title="localconvert"
        description="Choose a file converter category"
      >
        <SidebarNav
          activeCategory={activeCategory}
          onSelectCategory={handleSelectCategory}
        />
      </Sheet>
    </div>
  );
}

export default App;
