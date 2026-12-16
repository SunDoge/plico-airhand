import { workspace } from "anvix/workspace";
import { git } from "anvix/git";

workspace({ name: "plico_airhand" });

git.repository({
  name: "airhand",
  url: "https://github.com/sqlpxc/airhand.git",
  commit: "5b96bada0501ca107e823cc5407b06b5b8276c0c",
  patches: ["patches/airhand-native-frontend.patch"],
});
