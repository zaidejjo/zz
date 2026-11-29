package main

import (
	"fmt"
	"math"
	"os"
)

func runLoop() {
	var s int64
	for i := int64(0); i < 10000000; i++ {
		s += i
	}
	fmt.Println(s)
}
func fib(n int) int {
	if n <= 1 {
		return n
	}
	return fib(n-1) + fib(n-2)
}
func runStr() {
	s := ""
	for i := 0; i < 20000; i++ {
		s += "a"
	}
	fmt.Println(len(s))
}
func runMath() {
	acc := 0.0
	for i := 0; i < 1000000; i++ {
		x := float64(i) * 0.001
		acc += math.Sin(x) + math.Cos(x) + math.Log(x+1.0) + math.Sqrt(x+1.0) + math.Pow(x+1.0, 2.0)
	}
	fmt.Println(acc)
}
func main() {
	switch os.Args[1] {
	case "loop":
		runLoop()
	case "fib":
		fmt.Println(fib(30))
	case "str":
		runStr()
	case "math":
		runMath()
	}
}
