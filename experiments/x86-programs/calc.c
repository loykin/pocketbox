#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <math.h>
static unsigned fib(unsigned n){return n<2?n:fib(n-1)+fib(n-2);}
int main(int c,char**v){
 if(c<2)return 2;
 if(!strcmp(v[1],"fib")){printf("%u\n",fib(atoi(v[2])));return 0;}
 if(!strcmp(v[1],"mem")){int n=1<<20;uint32_t*a=malloc(n*4);uint32_t x=1;for(int i=0;i<n;i++)a[i]=i;
  for(long i=0;i<atol(v[2]);i++){x=x*1664525u+1013904223u;uint32_t j=x&(n-1);a[j]+=a[(j*7)&(n-1)]^x;}
  uint32_t s=0;for(int i=0;i<n;i++)s=s*31+a[i];printf("%u\n",s);return 0;}
 if(!strcmp(v[1],"fp")){int n=atoi(v[2]);static double a[128][128],b[128][128],m[128][128];
  for(int i=0;i<128;i++)for(int j=0;j<128;j++){a[i][j]=i+j*.5;b[i][j]=i-j*.25;}
  for(int r=0;r<n;r++)for(int i=0;i<128;i++)for(int k=0;k<128;k++)for(int j=0;j<128;j++)m[i][j]+=a[i][k]*b[k][j];
  printf("%.3f %.6f\n",m[5][7],sqrt(fabs(m[9][9])));return 0;}
 return 2;}
