import { git } from "anvix/git";

workspace({ name: "plico_airhand" });

git.repository({
  name: "airhand",
  url: "https://github.com/sqlpxc/airhand.git",
  commit: "0bad5b5bbd8e26a8497bba0ad6598a48a03e1481",
  patches: ["patches/airhand-native-frontend.patch"],
});
