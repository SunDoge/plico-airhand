import { workspace } from "anvix/workspace";
import { git } from "anvix/git";

workspace({ name: "plico_airhand" });

git.repository({
  name: "airhand",
  url: "https://github.com/sqlpxc/airhand.git",
  commit: "737a54eded943d5aea5eda20af95b9c88141c3ce",
  patches: ["patches/airhand-native-frontend.patch", "patches/airhand-windows-identity.patch"],
});
