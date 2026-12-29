import { useState } from "react";

import { AppHeader } from "@/components/layout/AppHeader";
import {
  AppSidebar,
  SidebarNav,
  type NavCategory,
} from "@/components/layout/AppSidebar";
import { Sheet } from "@/components/ui/sheet";
import { AudioPage } from "@/features/audio/AudioPage";
import { DocumentsPage } from "@/features/documents/DocumentsPage";
import { ImagesPage } from "@/features/images/ImagesPage";
import { VideoPage } from "@/features/video/VideoPage";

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
          <div
            hidden={activeCategory !== "documents"}
            aria-hidden={activeCategory !== "documents"}
            className={activeCategory === "documents" ? undefined : "hidden"}
          >
            <DocumentsPage isActive={activeCategory === "documents"} />
          </div>
          <div
            hidden={activeCategory !== "images"}
            aria-hidden={activeCategory !== "images"}
            className={activeCategory === "images" ? undefined : "hidden"}
          >
            <ImagesPage isActive={activeCategory === "images"} />
          </div>
          <div
            hidden={activeCategory !== "audio"}
            aria-hidden={activeCategory !== "audio"}
            className={activeCategory === "audio" ? undefined : "hidden"}
          >
            <AudioPage isActive={activeCategory === "audio"} />
          </div>
          <div
            hidden={activeCategory !== "video"}
            aria-hidden={activeCategory !== "video"}
            className={activeCategory === "video" ? undefined : "hidden"}
          >
            <VideoPage isActive={activeCategory === "video"} />
          </div>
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
