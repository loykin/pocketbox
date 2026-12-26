// Containers, floating point, regular expressions, threads and exceptions
#include <algorithm>
#include <atomic>
#include <cmath>
#include <cstdio>
#include <map>
#include <numeric>
#include <random>
#include <regex>
#include <string>
#include <thread>
#include <vector>

int main() {
    std::map<std::string, std::vector<double>> m;
    std::mt19937 random(1);
    for (int i = 0; i < 200000; i++) m[std::to_string(random() % 1000)].push_back(std::sin(i));
    double sum = 0;
    for (auto &[k, v] : m) {
        std::sort(v.begin(), v.end());
        sum += std::accumulate(v.begin(), v.end(), 0.0);
    }
    std::regex e("a+b");
    std::vector<std::thread> threads;
    std::atomic<int> n{0};
    for (int i = 0; i < 8; i++)
        threads.emplace_back([&] {
            for (int j = 0; j < 100000; j++) n++;
        });
    for (auto &t : threads) t.join();
    long double q = 1;
    for (int i = 1; i < 30; i++) q *= i;
    try {
        throw 5;
    } catch (int x) {
        std::printf("%.6f %d %d %.10Lg %d\n", sum, (int)std::regex_search("xaab", e), n.load(), q, x);
    }
}
