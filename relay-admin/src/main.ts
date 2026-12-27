import { createApp } from "vue";
import App from "./App.vue";
import { router } from "./router";
import { configureNavigation } from "./services/operations";
import { applyDocumentLocale } from "./i18n";
import "./style.css";

applyDocumentLocale();
configureNavigation(router);
createApp(App).use(router).mount("#app");
