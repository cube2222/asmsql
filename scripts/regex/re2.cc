// Runs RE2 on one core: bench <function> <pattern> <replacement> <file with a string in each line>. Prints how many
// nanoseconds a string takes in the best of several rounds, and a number that depends on all results.
#include <algorithm>
#include <chrono>
#include <cstdio>
#include <fstream>
#include <string>
#include <vector>

#include "re2/re2.h"

int main(int argc, char** argv) {
  std::string function = argv[1], with = argv[3];
  std::ifstream file(argv[4]);
  std::vector<std::string> lines;
  for (std::string line; std::getline(file, line);) lines.push_back(line);
  RE2 re(argv[2]);
  // Without groups that aren't needed, it can use faster ways to match.
  int groups = function == "matches" ? 0 : function == "extract" ? 1 + (re.NumberOfCapturingGroups() > 0) : 1 + RE2::MaxSubmatch(with);
  if (!re.ok()) return 1;
  double best = 1e18;
  size_t result = 0;
  std::string out;
  for (int round = 0; round < 9; round++) {
    result = 0;
    auto start = std::chrono::steady_clock::now();
    for (const std::string& line : lines) {
      absl::string_view found[10];
      if (function == "replace_all") {
        out.assign(line);
        RE2::GlobalReplace(&out, re, with);
        result += out.size();
        continue;
      }
      bool matches = re.Match(line, 0, line.size(), RE2::UNANCHORED, found, groups);
      if (function == "matches") {
        result += matches;
      } else if (function == "extract") {
        result += matches ? found[groups - 1].size() : 0;
      } else if (matches) {
        // Always into the same memory.
        out.assign(line.data(), found[0].data() - line.data());
        re.Rewrite(&out, with, found, groups);
        const char* end = found[0].data() + found[0].size();
        out.append(end, line.data() + line.size() - end);
        result += out.size();
      } else {
        result += line.size();
      }
    }
    double ns = std::chrono::duration<double, std::nano>(std::chrono::steady_clock::now() - start).count();
    best = std::min(best, ns / lines.size());
  }
  printf("%.1f %zu\n", best, result);
}
